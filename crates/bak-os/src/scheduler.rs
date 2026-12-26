//! Cross-OS background scheduler adapters implementing [`Scheduler`].
//!
//! - [`SystemdUserScheduler`] (Linux): writes `bak-<slug>.{service,timer}` with
//!   `Persistent=true`, `OnBootSec`, `OnUnitActiveSec`, and `OnCalendar` where
//!   applicable, invoking `systemctl --user` with discrete arguments.
//! - [`LaunchdScheduler`] (macOS): writes `com.bak.<slug>.plist` using
//!   `StartCalendarInterval` (never `StartInterval`) and invokes `launchctl`.
//! - [`TaskScheduler`] (Windows): writes Task Scheduler 2.0 XML with battery
//!   execution allowed and `StartWhenAvailable=true`, invoking `schtasks.exe`
//!   with discrete arguments.
//!
//! No shell interpreter is ever spawned; strict [`ProfileSlug`] validation plus
//! executable-path control-character checks prevent command/unit injection.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use bak_core::agents::OsPlatform;
use bak_core::error::SchedulerError;
use bak_core::ports::{ScheduleInterval, ScheduleStatus, Scheduler};
use bak_core::types::ProfileSlug;

use crate::fs::write_file_atomic_in_dir;
use crate::paths::EnvPaths;

const UNIT_FILE_MODE: u32 = 0o644;
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Discrete subprocess specification executed without a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// Captured stdout/stderr summary from a scheduler subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Parsed subset of `systemctl --user show` properties for status/heartbeat checks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemdUnitState {
    /// `ActiveState=` property (e.g. `active`, `inactive`).
    pub active_state: Option<String>,
    /// `UnitFileState=` property (e.g. `enabled`, `disabled`, `not-found`).
    pub unit_file_state: Option<String>,
    /// `LastTriggerUSec=` property when reported by systemd.
    pub last_trigger_usec: Option<String>,
}

fn validate_exe_path(exe_path: &str) -> Result<(), SchedulerError> {
    if exe_path.trim().is_empty() || exe_path.chars().any(char::is_control) {
        return Err(SchedulerError::InvalidExecutablePath);
    }
    Ok(())
}

fn validate_interval(interval: ScheduleInterval) -> Result<(), SchedulerError> {
    match interval {
        ScheduleInterval::Minutes(0) => Err(SchedulerError::Backend {
            context: "validate schedule interval: minutes must be >= 1".to_owned(),
        }),
        ScheduleInterval::Daily { hour, minute } if hour > 23 || minute > 59 => {
            Err(SchedulerError::Backend {
                context: "validate schedule interval: daily hour/minute out of range".to_owned(),
            })
        }
        _ => Ok(()),
    }
}

fn unit_stem(slug: &ProfileSlug) -> String {
    format!("bak-{}", slug.as_str())
}

fn launchd_label(slug: &ProfileSlug) -> String {
    format!("com.bak.{}", slug.as_str())
}

fn task_name(slug: &ProfileSlug) -> String {
    format!(r"\bak\bak-{}", slug.as_str())
}

fn escape_systemd_exec(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn run_process(spec: &CommandSpec) -> Result<CommandOutput, SchedulerError> {
    let output = Command::new(&spec.program)
        .args(&spec.args)
        .output()
        .map_err(|err| SchedulerError::Backend {
            context: format!("spawn {}: {:?}", spec.program, err.kind()),
        })?;
    Ok(CommandOutput {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn map_fs_to_scheduler(step: &str, err: &bak_core::error::FsError) -> SchedulerError {
    SchedulerError::Backend {
        context: format!("{step}: {err}"),
    }
}

/// Linux `systemd --user` scheduler managing `bak-<slug>.{service,timer}`.
#[derive(Debug, Clone)]
pub struct SystemdUserScheduler {
    unit_dir: PathBuf,
    state_dir: PathBuf,
}

impl SystemdUserScheduler {
    /// Creates a systemd user scheduler writing unit files into `unit_dir` and
    /// heartbeat metadata into `state_dir`.
    #[must_use]
    pub const fn new(unit_dir: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            unit_dir,
            state_dir,
        }
    }

    /// Renders the `bak-<slug>.service` unit file with escaped `ExecStart`.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError::InvalidExecutablePath`] if `exe_path` is empty
    /// or contains control characters.
    pub fn render_service(slug: &ProfileSlug, exe_path: &str) -> Result<String, SchedulerError> {
        validate_exe_path(exe_path)?;
        let escaped_exe = escape_systemd_exec(exe_path);
        let slug_str = slug.as_str();
        Ok(format!(
            "[Unit]\n\
             Description=bak scheduled snapshot ({slug_str})\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             TimeoutStartSec=60s\n\
             MemoryMax=256M\n\
             ExecStart=\"{escaped_exe}\" snap --if-changed --reason scheduled --label {slug_str}\n"
        ))
    }

    /// Renders the `bak-<slug>.timer` unit file with `Persistent=true` and
    /// monotonic + calendar catch-up triggers.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if `interval` contains an invalid cadence.
    pub fn render_timer(
        slug: &ProfileSlug,
        interval: ScheduleInterval,
    ) -> Result<String, SchedulerError> {
        validate_interval(interval)?;
        let slug_str = slug.as_str();
        let mut out = format!(
            "[Unit]\n\
             Description=bak scheduled snapshot timer ({slug_str})\n\
             \n\
             [Timer]\n\
             Persistent=true\n\
             OnBootSec=2min\n"
        );
        match interval {
            ScheduleInterval::Minutes(m) => {
                let _ = writeln!(out, "OnUnitActiveSec={m}min");
                if m <= 59 {
                    let _ = writeln!(out, "OnCalendar=*:0/{m}");
                }
            }
            ScheduleInterval::Hourly => {
                out.push_str("OnUnitActiveSec=1h\nOnCalendar=hourly\n");
            }
            ScheduleInterval::Daily { hour, minute } => {
                out.push_str("OnUnitActiveSec=24h\n");
                let _ = writeln!(out, "OnCalendar=*-*-* {hour:02}:{minute:02}:00");
            }
        }
        out.push_str("\n[Install]\nWantedBy=timers.target\n");
        Ok(out)
    }

    /// Parses `systemctl --user show` key=value output.
    #[must_use]
    pub fn parse_show_output(stdout: &str) -> SystemdUnitState {
        let mut state = SystemdUnitState::default();
        for line in stdout.lines() {
            if let Some((key, value)) = line.split_once('=') {
                let trimmed = value.trim();
                let opt = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
                match key.trim() {
                    "ActiveState" => state.active_state = opt,
                    "UnitFileState" => state.unit_file_state = opt,
                    "LastTriggerUSec" => state.last_trigger_usec = opt,
                    _ => {}
                }
            }
        }
        state
    }

    /// Parses the Unix-seconds heartbeat file written after scheduled runs.
    #[must_use]
    pub fn parse_last_run_unix(contents: &str) -> Option<i64> {
        let parsed = contents.trim().parse::<i64>().ok()?;
        (parsed >= 0).then_some(parsed)
    }

    /// Returns `true` when `last_run_unix` is missing or older than `max_age_secs`.
    #[must_use]
    pub const fn is_heartbeat_stale(
        last_run_unix: Option<i64>,
        now_unix: i64,
        max_age_secs: i64,
    ) -> bool {
        match last_run_unix {
            None => true,
            Some(last) => now_unix.saturating_sub(last) > max_age_secs,
        }
    }

    /// Records the last scheduled run timestamp for stale-heartbeat diagnostics.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if writing the heartbeat file fails.
    pub fn record_last_run(
        &self,
        slug: &ProfileSlug,
        unix_secs: i64,
    ) -> Result<(), SchedulerError> {
        let name = format!("scheduler-{}.last-run", slug.as_str());
        let body = format!("{unix_secs}\n");
        write_file_atomic_in_dir(&self.state_dir, &name, body.as_bytes(), PRIVATE_FILE_MODE)
            .map_err(|err| map_fs_to_scheduler("record scheduler heartbeat", &err))
    }

    /// Reads the last recorded scheduled run timestamp, if present.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if the heartbeat file exists but cannot be read.
    pub fn last_run(&self, slug: &ProfileSlug) -> Result<Option<i64>, SchedulerError> {
        let path = self
            .state_dir
            .join(format!("scheduler-{}.last-run", slug.as_str()));
        match std::fs::read_to_string(path) {
            Ok(contents) => Ok(Self::parse_last_run_unix(&contents)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(SchedulerError::Backend {
                context: format!("read scheduler heartbeat: {:?}", err.kind()),
            }),
        }
    }

    fn parse_interval_from_timer(timer_contents: &str) -> Option<ScheduleInterval> {
        for line in timer_contents.lines() {
            if let Some(cal) = line.trim().strip_prefix("OnCalendar=") {
                if cal == "hourly" {
                    return Some(ScheduleInterval::Hourly);
                }
                if let Some(rest) = cal.strip_prefix("*-*-* ")
                    && let Some((hh, mm_ss)) = rest.split_once(':')
                    && let Some((mm, _)) = mm_ss.split_once(':')
                    && let (Ok(hour), Ok(minute)) = (hh.parse::<u8>(), mm.parse::<u8>())
                    && hour <= 23
                    && minute <= 59
                {
                    return Some(ScheduleInterval::Daily { hour, minute });
                }
            }
        }
        for line in timer_contents.lines() {
            if let Some(active) = line.trim().strip_prefix("OnUnitActiveSec=") {
                if let Some(mins) = active.strip_suffix("min")
                    && let Ok(val) = mins.parse::<u16>()
                    && val > 0
                {
                    return Some(ScheduleInterval::Minutes(val));
                }
                if active == "1h" {
                    return Some(ScheduleInterval::Hourly);
                }
            }
        }
        None
    }

    pub(crate) fn install_with<F>(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
        mut run: F,
    ) -> Result<(), SchedulerError>
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let service = Self::render_service(slug, exe_path)?;
        let timer = Self::render_timer(slug, interval)?;
        let stem = unit_stem(slug);
        let timer_unit = format!("{stem}.timer");
        write_scheduler_file(
            &self.unit_dir,
            &format!("{stem}.service"),
            service.as_bytes(),
            UNIT_FILE_MODE,
            "write systemd service unit",
        )?;
        write_scheduler_file(
            &self.unit_dir,
            &timer_unit,
            timer.as_bytes(),
            UNIT_FILE_MODE,
            "write systemd timer unit",
        )?;
        run_checked(
            &mut run,
            &command_spec("systemctl", ["--user", "daemon-reload"]),
            "systemctl daemon-reload failed",
        )?;
        run_checked(
            &mut run,
            &command_spec("systemctl", ["--user", "enable", "--now", &timer_unit]),
            "systemctl enable timer failed",
        )
    }

    pub(crate) fn remove_with<F>(
        &self,
        slug: &ProfileSlug,
        mut run: F,
    ) -> Result<(), SchedulerError>
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let stem = unit_stem(slug);
        let timer_path = self.unit_dir.join(format!("{stem}.timer"));
        let service_path = self.unit_dir.join(format!("{stem}.service"));
        let existed = timer_path.exists() || service_path.exists();

        let disable = CommandSpec {
            program: "systemctl".to_owned(),
            args: vec![
                "--user".to_owned(),
                "disable".to_owned(),
                "--now".to_owned(),
                format!("{stem}.timer"),
            ],
        };
        let _ = run(&disable);

        remove_if_exists(&timer_path, "remove systemd timer")?;
        remove_if_exists(&service_path, "remove systemd service")?;

        if existed {
            let reload = CommandSpec {
                program: "systemctl".to_owned(),
                args: vec!["--user".to_owned(), "daemon-reload".to_owned()],
            };
            let _ = run(&reload);
        }
        Ok(())
    }

    pub(crate) fn status_with<F>(&self, slug: &ProfileSlug, mut run: F) -> ScheduleStatus
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let stem = unit_stem(slug);
        let timer_path = self.unit_dir.join(format!("{stem}.timer"));
        let interval = std::fs::read_to_string(&timer_path)
            .ok()
            .and_then(|contents| Self::parse_interval_from_timer(&contents));

        let show = CommandSpec {
            program: "systemctl".to_owned(),
            args: vec![
                "--user".to_owned(),
                "show".to_owned(),
                "--property=ActiveState,UnitFileState,LastTriggerUSec".to_owned(),
                format!("{stem}.timer"),
            ],
        };
        let Ok(out) = run(&show) else {
            return if timer_path.exists() {
                ScheduleStatus::Unknown
            } else {
                ScheduleStatus::NotInstalled
            };
        };
        if !out.success {
            return if timer_path.exists() {
                ScheduleStatus::Unknown
            } else {
                ScheduleStatus::NotInstalled
            };
        }
        let parsed = Self::parse_show_output(&out.stdout);
        match parsed.unit_file_state.as_deref() {
            Some("enabled" | "enabled-runtime" | "static") => ScheduleStatus::Installed {
                enabled: true,
                interval,
            },
            Some("disabled" | "masked") => ScheduleStatus::Installed {
                enabled: false,
                interval,
            },
            Some("not-found") | None if !timer_path.exists() => ScheduleStatus::NotInstalled,
            _ if timer_path.exists() => ScheduleStatus::Installed {
                enabled: parsed.active_state.as_deref() == Some("active"),
                interval,
            },
            _ => ScheduleStatus::Unknown,
        }
    }
}

impl Scheduler for SystemdUserScheduler {
    fn install(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<(), SchedulerError> {
        self.install_with(slug, interval, exe_path, run_process)
    }

    fn remove(&self, slug: &ProfileSlug) -> Result<(), SchedulerError> {
        self.remove_with(slug, run_process)
    }

    fn status(&self, slug: &ProfileSlug) -> Result<ScheduleStatus, SchedulerError> {
        Ok(self.status_with(slug, run_process))
    }
}

/// macOS `launchd` scheduler managing `~/Library/LaunchAgents/com.bak.<slug>.plist`.
#[derive(Debug, Clone)]
pub struct LaunchdScheduler {
    agents_dir: PathBuf,
}

impl LaunchdScheduler {
    /// Creates a `launchd` scheduler writing plists into `agents_dir`.
    #[must_use]
    pub const fn new(agents_dir: PathBuf) -> Self {
        Self { agents_dir }
    }

    /// Renders a launchd property list using `StartCalendarInterval` (never `StartInterval`).
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if `exe_path` or `interval` is invalid.
    pub fn render_plist(
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<String, SchedulerError> {
        validate_exe_path(exe_path)?;
        validate_interval(interval)?;

        let label = launchd_label(slug);
        let escaped_exe = escape_xml(exe_path);
        let slug_str = slug.as_str();
        let calendar_block = render_launchd_calendar(interval);

        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
               <key>Label</key>\n\
               <string>{label}</string>\n\
               <key>ProgramArguments</key>\n\
               <array>\n\
                 <string>{escaped_exe}</string>\n\
                 <string>snap</string>\n\
                 <string>--if-changed</string>\n\
                 <string>--reason</string>\n\
                 <string>scheduled</string>\n\
                 <string>--label</string>\n\
                 <string>{slug_str}</string>\n\
               </array>\n\
               <key>StartCalendarInterval</key>\n\
             {calendar_block}\
               <key>RunAtLoad</key>\n\
               <false/>\n\
             </dict>\n\
             </plist>\n"
        ))
    }

    pub(crate) fn install_with<F>(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
        mut run: F,
    ) -> Result<(), SchedulerError>
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let plist = Self::render_plist(slug, interval, exe_path)?;
        let file_name = format!("{}.plist", launchd_label(slug));
        write_scheduler_file(
            &self.agents_dir,
            &file_name,
            plist.as_bytes(),
            UNIT_FILE_MODE,
            "write launchd plist",
        )?;
        let plist_path = self.agents_dir.join(&file_name);
        let plist_str = path_to_utf8(&plist_path, "launchd plist path is not valid utf-8")?;
        let _ = run(&command_spec("launchctl", ["unload", plist_str]));
        run_checked(
            &mut run,
            &command_spec("launchctl", ["load", "-w", plist_str]),
            "launchctl load failed",
        )
    }

    pub(crate) fn remove_with<F>(
        &self,
        slug: &ProfileSlug,
        mut run: F,
    ) -> Result<(), SchedulerError>
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let plist_path = self
            .agents_dir
            .join(format!("{}.plist", launchd_label(slug)));
        if let Some(plist_str) = plist_path.to_str() {
            let unload = CommandSpec {
                program: "launchctl".to_owned(),
                args: vec!["unload".to_owned(), plist_str.to_owned()],
            };
            let _ = run(&unload);
        }
        remove_if_exists(&plist_path, "remove launchd plist")
    }

    pub(crate) fn status_with<F>(&self, slug: &ProfileSlug, mut run: F) -> ScheduleStatus
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let label = launchd_label(slug);
        let plist_path = self.agents_dir.join(format!("{label}.plist"));
        let list = CommandSpec {
            program: "launchctl".to_owned(),
            args: vec!["list".to_owned(), label],
        };
        match run(&list) {
            Ok(out) if out.success => ScheduleStatus::Installed {
                enabled: true,
                interval: None,
            },
            Ok(_) if plist_path.exists() => ScheduleStatus::Installed {
                enabled: false,
                interval: None,
            },
            Err(_) if plist_path.exists() => ScheduleStatus::Unknown,
            Ok(_) | Err(_) => ScheduleStatus::NotInstalled,
        }
    }
}

fn render_launchd_calendar(interval: ScheduleInterval) -> String {
    match interval {
        ScheduleInterval::Daily { hour, minute } => format!(
            "  <dict>\n\
               <key>Hour</key>\n\
               <integer>{hour}</integer>\n\
               <key>Minute</key>\n\
               <integer>{minute}</integer>\n\
             </dict>\n"
        ),
        ScheduleInterval::Hourly => "  <dict>\n\
               <key>Minute</key>\n\
               <integer>0</integer>\n\
             </dict>\n"
            .to_owned(),
        ScheduleInterval::Minutes(m) if m >= 60 => "  <dict>\n\
               <key>Minute</key>\n\
               <integer>0</integer>\n\
             </dict>\n"
            .to_owned(),
        ScheduleInterval::Minutes(m) => {
            let mut out = String::from("  <array>\n");
            let mut minute = 0u16;
            while minute < 60 {
                let _ = writeln!(
                    out,
                    "    <dict><key>Minute</key><integer>{minute}</integer></dict>"
                );
                minute += m;
            }
            out.push_str("  </array>\n");
            out
        }
    }
}

impl Scheduler for LaunchdScheduler {
    fn install(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<(), SchedulerError> {
        self.install_with(slug, interval, exe_path, run_process)
    }

    fn remove(&self, slug: &ProfileSlug) -> Result<(), SchedulerError> {
        self.remove_with(slug, run_process)
    }

    fn status(&self, slug: &ProfileSlug) -> Result<ScheduleStatus, SchedulerError> {
        Ok(self.status_with(slug, run_process))
    }
}

/// Windows Task Scheduler adapter invoking `schtasks.exe` with discrete arguments
/// and Task Scheduler 2.0 XML (`StartWhenAvailable=true`, battery allowed).
#[derive(Debug, Clone)]
pub struct TaskScheduler {
    state_dir: PathBuf,
}

impl TaskScheduler {
    /// Creates a Windows Task Scheduler adapter persisting task XML files in `state_dir`.
    #[must_use]
    pub const fn new(state_dir: PathBuf) -> Self {
        Self { state_dir }
    }

    /// Renders Task Scheduler 2.0 XML allowing battery execution and missed-run catch-up.
    ///
    /// # Errors
    ///
    /// Returns [`SchedulerError`] if `exe_path` or `interval` is invalid.
    pub fn render_xml(
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<String, SchedulerError> {
        validate_exe_path(exe_path)?;
        validate_interval(interval)?;

        let escaped_exe = escape_xml(exe_path);
        let slug_str = slug.as_str();
        let trigger = match interval {
            ScheduleInterval::Minutes(m) => format!(
                "    <TimeTrigger>\n\
                   <Repetition>\n\
                     <Interval>PT{m}M</Interval>\n\
                     <StopAtDurationEnd>false</StopAtDurationEnd>\n\
                   </Repetition>\n\
                   <StartBoundary>2026-01-01T00:00:00</StartBoundary>\n\
                   <Enabled>true</Enabled>\n\
                 </TimeTrigger>\n"
            ),
            ScheduleInterval::Hourly => "    <TimeTrigger>\n\
                   <Repetition>\n\
                     <Interval>PT1H</Interval>\n\
                     <StopAtDurationEnd>false</StopAtDurationEnd>\n\
                   </Repetition>\n\
                   <StartBoundary>2026-01-01T00:00:00</StartBoundary>\n\
                   <Enabled>true</Enabled>\n\
                 </TimeTrigger>\n"
                .to_owned(),
            ScheduleInterval::Daily { hour, minute } => format!(
                "    <CalendarTrigger>\n\
                   <StartBoundary>2026-01-01T{hour:02}:{minute:02}:00</StartBoundary>\n\
                   <Enabled>true</Enabled>\n\
                   <ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay>\n\
                 </CalendarTrigger>\n"
            ),
        };

        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
               <Triggers>\n\
             {trigger}\
               </Triggers>\n\
               <Settings>\n\
                 <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
                 <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
                 <StartWhenAvailable>true</StartWhenAvailable>\n\
                 <Enabled>true</Enabled>\n\
               </Settings>\n\
               <Actions Context=\"Author\">\n\
                 <Exec>\n\
                   <Command>{escaped_exe}</Command>\n\
                   <Arguments>snap --if-changed --reason scheduled --label {slug_str}</Arguments>\n\
                 </Exec>\n\
               </Actions>\n\
             </Task>\n"
        ))
    }

    /// Parses `schtasks.exe /Query /FO LIST` output into [`ScheduleStatus`].
    #[must_use]
    pub fn parse_query_output(stdout: &str) -> ScheduleStatus {
        for line in stdout.lines() {
            if let Some((_, val)) = line.split_once(':')
                && line.trim_start().starts_with("Status")
            {
                return match val.trim() {
                    "Ready" | "Running" => ScheduleStatus::Installed {
                        enabled: true,
                        interval: None,
                    },
                    "Disabled" => ScheduleStatus::Installed {
                        enabled: false,
                        interval: None,
                    },
                    _ => ScheduleStatus::Unknown,
                };
            }
        }
        ScheduleStatus::Unknown
    }

    pub(crate) fn install_with<F>(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
        mut run: F,
    ) -> Result<(), SchedulerError>
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let xml = Self::render_xml(slug, interval, exe_path)?;
        let file_name = format!("{}.xml", unit_stem(slug));
        write_scheduler_file(
            &self.state_dir,
            &file_name,
            xml.as_bytes(),
            PRIVATE_FILE_MODE,
            "write task scheduler xml",
        )?;
        let xml_path = self.state_dir.join(&file_name);
        let xml_str = path_to_utf8(&xml_path, "task scheduler xml path is not valid utf-8")?;
        let name = task_name(slug);
        run_checked(
            &mut run,
            &command_spec(
                "schtasks.exe",
                ["/Create", "/TN", &name, "/XML", xml_str, "/F"],
            ),
            "schtasks create failed",
        )
    }

    pub(crate) fn remove_with<F>(
        &self,
        slug: &ProfileSlug,
        mut run: F,
    ) -> Result<(), SchedulerError>
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let delete = CommandSpec {
            program: "schtasks.exe".to_owned(),
            args: vec![
                "/Delete".to_owned(),
                "/TN".to_owned(),
                task_name(slug),
                "/F".to_owned(),
            ],
        };
        let _ = run(&delete);
        let xml_path = self.state_dir.join(format!("{}.xml", unit_stem(slug)));
        remove_if_exists(&xml_path, "remove task scheduler xml")
    }

    pub(crate) fn status_with<F>(slug: &ProfileSlug, mut run: F) -> ScheduleStatus
    where
        F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
    {
        let query = CommandSpec {
            program: "schtasks.exe".to_owned(),
            args: vec![
                "/Query".to_owned(),
                "/TN".to_owned(),
                task_name(slug),
                "/FO".to_owned(),
                "LIST".to_owned(),
            ],
        };
        match run(&query) {
            Ok(out) if out.success => Self::parse_query_output(&out.stdout),
            Ok(_) => ScheduleStatus::NotInstalled,
            Err(_) => ScheduleStatus::Unknown,
        }
    }
}

impl Scheduler for TaskScheduler {
    fn install(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<(), SchedulerError> {
        self.install_with(slug, interval, exe_path, run_process)
    }

    fn remove(&self, slug: &ProfileSlug) -> Result<(), SchedulerError> {
        self.remove_with(slug, run_process)
    }

    fn status(&self, slug: &ProfileSlug) -> Result<ScheduleStatus, SchedulerError> {
        Ok(Self::status_with(slug, run_process))
    }
}

fn command_spec<const N: usize>(program: &str, args: [&str; N]) -> CommandSpec {
    CommandSpec {
        program: program.to_owned(),
        args: args.into_iter().map(str::to_owned).collect(),
    }
}

fn run_checked<F>(run: &mut F, spec: &CommandSpec, context: &str) -> Result<(), SchedulerError>
where
    F: FnMut(&CommandSpec) -> Result<CommandOutput, SchedulerError>,
{
    let out = run(spec)?;
    if !out.success {
        return Err(SchedulerError::Backend {
            context: context.to_owned(),
        });
    }
    Ok(())
}

fn write_scheduler_file(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    mode: u32,
    context: &str,
) -> Result<(), SchedulerError> {
    write_file_atomic_in_dir(dir, file_name, bytes, mode)
        .map_err(|err| map_fs_to_scheduler(context, &err))
}

fn path_to_utf8<'a>(path: &'a Path, context: &str) -> Result<&'a str, SchedulerError> {
    path.to_str().ok_or_else(|| SchedulerError::Backend {
        context: context.to_owned(),
    })
}

/// Platform-selected [`Scheduler`] implementation derived from [`EnvPaths`].
#[derive(Debug, Clone)]
pub enum NativeScheduler {
    /// Linux `systemd --user` backend.
    Systemd(SystemdUserScheduler),
    /// macOS `launchd` backend.
    Launchd(LaunchdScheduler),
    /// Windows Task Scheduler backend.
    WindowsTask(TaskScheduler),
}

impl NativeScheduler {
    /// Selects the native scheduler backend matching `paths.platform`.
    #[must_use]
    pub fn for_paths(paths: &EnvPaths) -> Self {
        match paths.platform {
            OsPlatform::Linux => Self::Systemd(SystemdUserScheduler::new(
                paths.config_root.join("systemd").join("user"),
                paths.state_dir.clone(),
            )),
            OsPlatform::MacOs => Self::Launchd(LaunchdScheduler::new(
                paths.home_dir.join("Library/LaunchAgents"),
            )),
            OsPlatform::Windows => Self::WindowsTask(TaskScheduler::new(paths.state_dir.clone())),
        }
    }
}

impl Scheduler for NativeScheduler {
    fn install(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<(), SchedulerError> {
        match self {
            Self::Systemd(backend) => backend.install(slug, interval, exe_path),
            Self::Launchd(backend) => backend.install(slug, interval, exe_path),
            Self::WindowsTask(backend) => backend.install(slug, interval, exe_path),
        }
    }

    fn remove(&self, slug: &ProfileSlug) -> Result<(), SchedulerError> {
        match self {
            Self::Systemd(backend) => backend.remove(slug),
            Self::Launchd(backend) => backend.remove(slug),
            Self::WindowsTask(backend) => backend.remove(slug),
        }
    }

    fn status(&self, slug: &ProfileSlug) -> Result<ScheduleStatus, SchedulerError> {
        match self {
            Self::Systemd(backend) => backend.status(slug),
            Self::Launchd(backend) => backend.status(slug),
            Self::WindowsTask(backend) => backend.status(slug),
        }
    }
}

fn remove_if_exists(path: &PathBuf, context: &str) -> Result<(), SchedulerError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SchedulerError::Backend {
            context: format!("{context}: {:?}", err.kind()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use tempfile::TempDir;

    use super::*;

    fn slug(raw: &str) -> ProfileSlug {
        ProfileSlug::parse(raw).unwrap()
    }

    #[test]
    fn systemd_service_and_timer_should_escape_exec_and_enable_persistent_catchup() {
        let s = slug("daily_home");
        let service =
            SystemdUserScheduler::render_service(&s, r#"/opt/bak app/100%/bin"bak"#).unwrap();
        assert!(service.contains("ExecStart=\"/opt/bak app/100%%/bin\\\"bak\" snap --if-changed --reason scheduled --label daily_home"));
        assert!(service.contains("TimeoutStartSec=60s"));
        assert!(service.contains("MemoryMax=256M"));
        assert!(!service.contains("/bin/sh"));

        let mins = SystemdUserScheduler::render_timer(&s, ScheduleInterval::Minutes(15)).unwrap();
        assert!(mins.contains("Persistent=true"));
        assert!(mins.contains("OnBootSec=2min"));
        assert!(mins.contains("OnUnitActiveSec=15min"));
        assert!(mins.contains("OnCalendar=*:0/15"));

        let daily = SystemdUserScheduler::render_timer(
            &s,
            ScheduleInterval::Daily {
                hour: 9,
                minute: 30,
            },
        )
        .unwrap();
        assert!(daily.contains("OnCalendar=*-*-* 09:30:00"));
        assert!(daily.contains("Persistent=true"));
    }

    #[test]
    fn systemd_install_status_remove_should_use_discrete_args_and_parse_heartbeat() {
        let dir = TempDir::new().unwrap();
        let sched = SystemdUserScheduler::new(dir.path().join("units"), dir.path().join("state"));
        let s = slug("work-1");
        let calls: RefCell<Vec<CommandSpec>> = RefCell::new(Vec::new());

        sched
            .install_with(&s, ScheduleInterval::Hourly, "/usr/bin/bak", |spec| {
                calls.borrow_mut().push(spec.clone());
                Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
            .unwrap();

        assert!(dir.path().join("units/bak-work-1.service").exists());
        assert!(dir.path().join("units/bak-work-1.timer").exists());
        assert_eq!(calls.borrow().len(), 2);
        assert_eq!(calls.borrow()[0].program, "systemctl");
        assert_eq!(calls.borrow()[0].args, vec!["--user", "daemon-reload"]);
        assert_eq!(
            calls.borrow()[1].args,
            vec!["--user", "enable", "--now", "bak-work-1.timer"]
        );

        let status = sched.status_with(&s, |_| {
            Ok(CommandOutput {
                success: true,
                stdout: "ActiveState=active\nUnitFileState=enabled\nLastTriggerUSec=Mon 2026-12-25 01:00:00 UTC\n".to_owned(),
                stderr: String::new(),
            })
        });
        assert_eq!(
            status,
            ScheduleStatus::Installed {
                enabled: true,
                interval: Some(ScheduleInterval::Hourly),
            }
        );

        sched.record_last_run(&s, 1_700_000_000).unwrap();
        let last = sched.last_run(&s).unwrap();
        assert_eq!(last, Some(1_700_000_000));
        assert!(!SystemdUserScheduler::is_heartbeat_stale(
            last,
            1_700_003_600,
            7_200
        ));
        assert!(SystemdUserScheduler::is_heartbeat_stale(
            last,
            1_700_010_000,
            7_200
        ));

        sched
            .remove_with(&s, |_| {
                Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
            .unwrap();
        assert!(!dir.path().join("units/bak-work-1.timer").exists());
        assert!(!dir.path().join("units/bak-work-1.service").exists());
    }

    #[test]
    fn launchd_plist_should_use_start_calendar_interval_and_never_start_interval() {
        let s = slug("mac");
        let plist = LaunchdScheduler::render_plist(
            &s,
            ScheduleInterval::Minutes(20),
            "/Applications/Bak & Co/bak",
        )
        .unwrap();
        assert!(plist.contains("<key>StartCalendarInterval</key>"));
        assert!(!plist.contains("StartInterval"));
        assert!(plist.contains("Bak &amp; Co/bak"));
        assert!(plist.contains("<integer>0</integer>"));
        assert!(plist.contains("<integer>20</integer>"));
        assert!(plist.contains("<integer>40</integer>"));
    }

    #[test]
    fn task_scheduler_xml_should_allow_battery_and_start_when_available() {
        let s = slug("win");
        let xml = TaskScheduler::render_xml(
            &s,
            ScheduleInterval::Daily {
                hour: 8,
                minute: 15,
            },
            r"C:\Program Files\bak\bak.exe",
        )
        .unwrap();
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
        assert!(xml.contains("2026-01-01T08:15:00"));

        let parsed = TaskScheduler::parse_query_output("TaskName: \\bak\\bak-win\nStatus: Ready\n");
        assert_eq!(
            parsed,
            ScheduleStatus::Installed {
                enabled: true,
                interval: None,
            }
        );
        let disabled = TaskScheduler::parse_query_output("Status: Disabled\n");
        assert_eq!(
            disabled,
            ScheduleStatus::Installed {
                enabled: false,
                interval: None,
            }
        );
    }

    #[test]
    fn scheduler_renderers_should_reject_injection_chars_and_invalid_intervals() {
        let s = slug("safe");
        assert!(matches!(
            SystemdUserScheduler::render_service(&s, "/bin/bak\nExecStart=/bin/sh"),
            Err(SchedulerError::InvalidExecutablePath)
        ));
        assert!(matches!(
            LaunchdScheduler::render_plist(&s, ScheduleInterval::Minutes(0), "/bin/bak"),
            Err(SchedulerError::Backend { .. })
        ));
        assert!(matches!(
            TaskScheduler::render_xml(
                &s,
                ScheduleInterval::Daily {
                    hour: 24,
                    minute: 0
                },
                "bak.exe"
            ),
            Err(SchedulerError::Backend { .. })
        ));
    }

    #[test]
    fn launchd_install_status_remove_and_interval_variants_work_with_fake_runner() {
        let dir = TempDir::new().unwrap();
        let agents_dir = dir.path().join("LaunchAgents");
        let sched = LaunchdScheduler::new(agents_dir.clone());
        let s = slug("mac-1");
        let calls: RefCell<Vec<CommandSpec>> = RefCell::new(Vec::new());

        let hourly =
            LaunchdScheduler::render_plist(&s, ScheduleInterval::Hourly, "/bin/bak").unwrap();
        assert!(hourly.contains("<key>Minute</key>"));
        let daily = LaunchdScheduler::render_plist(
            &s,
            ScheduleInterval::Daily {
                hour: 7,
                minute: 45,
            },
            "/bin/bak",
        )
        .unwrap();
        assert!(daily.contains("<integer>7</integer>"));
        assert!(daily.contains("<integer>45</integer>"));

        sched
            .install_with(
                &s,
                ScheduleInterval::Minutes(30),
                "/usr/local/bin/bak",
                |spec| {
                    calls.borrow_mut().push(spec.clone());
                    Ok(CommandOutput {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                },
            )
            .unwrap();
        assert!(agents_dir.join("com.bak.mac-1.plist").exists());
        assert_eq!(calls.borrow()[0].args[0], "unload");
        assert_eq!(calls.borrow()[1].args[0], "load");

        assert_eq!(
            sched.status_with(&s, |_| Ok(CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })),
            ScheduleStatus::Installed {
                enabled: true,
                interval: None,
            }
        );
        assert_eq!(
            sched.status_with(&s, |_| Ok(CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: String::new(),
            })),
            ScheduleStatus::Installed {
                enabled: false,
                interval: None,
            }
        );
        assert_eq!(
            sched.status_with(&s, |_| Err(SchedulerError::Unsupported)),
            ScheduleStatus::Unknown
        );

        sched
            .remove_with(&s, |_| {
                Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
            .unwrap();
        assert!(!agents_dir.join("com.bak.mac-1.plist").exists());
        assert_eq!(
            sched.status_with(&s, |_| Ok(CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: String::new(),
            })),
            ScheduleStatus::NotInstalled
        );
    }

    #[test]
    fn task_scheduler_install_status_remove_and_interval_variants_work_with_fake_runner() {
        let dir = TempDir::new().unwrap();
        let state_dir = dir.path().join("state");
        let sched = TaskScheduler::new(state_dir.clone());
        let s = slug("win-1");
        let calls: RefCell<Vec<CommandSpec>> = RefCell::new(Vec::new());

        let mins = TaskScheduler::render_xml(&s, ScheduleInterval::Minutes(15), "bak.exe").unwrap();
        assert!(mins.contains("PT15M"));
        let hourly = TaskScheduler::render_xml(&s, ScheduleInterval::Hourly, "bak.exe").unwrap();
        assert!(hourly.contains("PT1H"));

        sched
            .install_with(&s, ScheduleInterval::Hourly, "C:\\bak\\bak.exe", |spec| {
                calls.borrow_mut().push(spec.clone());
                Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
            .unwrap();
        assert!(state_dir.join("bak-win-1.xml").exists());
        assert_eq!(calls.borrow()[0].program, "schtasks.exe");
        assert_eq!(calls.borrow()[0].args[0], "/Create");

        assert_eq!(
            TaskScheduler::status_with(&s, |_| Ok(CommandOutput {
                success: true,
                stdout: "Status: Running\n".to_owned(),
                stderr: String::new(),
            })),
            ScheduleStatus::Installed {
                enabled: true,
                interval: None,
            }
        );
        assert_eq!(
            TaskScheduler::status_with(&s, |_| Ok(CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: String::new(),
            })),
            ScheduleStatus::NotInstalled
        );
        assert_eq!(
            TaskScheduler::status_with(&s, |_| Err(SchedulerError::Unsupported)),
            ScheduleStatus::Unknown
        );
        assert_eq!(
            TaskScheduler::parse_query_output("Status: UnknownState\n"),
            ScheduleStatus::Unknown
        );
        assert_eq!(
            TaskScheduler::parse_query_output("NoStatusLineHere\n"),
            ScheduleStatus::Unknown
        );

        sched
            .remove_with(&s, |_| {
                Ok(CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
            .unwrap();
        assert!(!state_dir.join("bak-win-1.xml").exists());
        assert!(
            sched
                .remove_with(&s, |_| Ok(CommandOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: String::new(),
                }))
                .is_ok()
        );

        let err = sched.install_with(&s, ScheduleInterval::Hourly, "bak.exe", |_| {
            Ok(CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "access denied".to_owned(),
            })
        });
        assert!(err.is_err());

        // Exercise NativeScheduler::for_paths on all 3 platforms without invoking OS binaries.
        for platform in [OsPlatform::Linux, OsPlatform::MacOs, OsPlatform::Windows] {
            let paths = EnvPaths {
                platform,
                home_dir: dir.path().join("home"),
                config_root: dir.path().join("config"),
                data_root: dir.path().join("data"),
                state_root: dir.path().join("state"),
                config_file: dir.path().join("config/bak/v2/config.toml"),
                store_dir: dir.path().join("data/bak/v2/store"),
                state_dir: dir.path().join("state/bak/v2"),
                v1_legacy_config_hint: dir.path().join("config/bak/config.json"),
            };
            let native = NativeScheduler::for_paths(&paths);
            assert!(matches!(
                (platform, native),
                (OsPlatform::Linux, NativeScheduler::Systemd(_))
                    | (OsPlatform::MacOs, NativeScheduler::Launchd(_))
                    | (OsPlatform::Windows, NativeScheduler::WindowsTask(_))
            ));
        }
    }
}
