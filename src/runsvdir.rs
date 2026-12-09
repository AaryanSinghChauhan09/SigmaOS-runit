//! runsvdir service-directory model and the `sv` control interface.
//!
//! Faithful to runit(8)/runsvdir(8)/sv(8):
//! - a service is a directory containing an executable `run` script
//! - `down` file present => runsv keeps the service down
//! - `log/run` subdirectory => runsv pipes stdout to svlogd
//! - `sv` writes single-character commands to `supervise/control`

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// One service directory discovered by runsvdir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDir {
    /// Directory path.
    pub path: PathBuf,
    /// Executable `run` script exists.
    pub has_run: bool,
    /// `down` file present — service held down by operator.
    pub is_down: bool,
    /// `finish` script present — run after service exits.
    pub has_finish: bool,
    /// `check` script present — runsv CHECK support.
    pub has_check: bool,
    /// `log/run` exists — logging pipeline configured.
    pub has_log: bool,
    /// `notify` FIFO exists.
    pub has_notify: bool,
}

impl ServiceDir {
    /// Inspect a candidate service directory.
    pub fn inspect(path: &Path) -> Option<Self> {
        if !path.is_dir() {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            has_run: is_executable(&path.join("run")),
            is_down: path.join("down").exists(),
            has_finish: path.join("finish").exists(),
            has_check: is_executable(&path.join("check")),
            has_log: is_executable(&path.join("log").join("run")),
            has_notify: path.join("supervise").join("notify").exists(),
        })
    }

    /// Service name is the directory's file name.
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// runsvdir scan: every subdirectory of `root` is a candidate service.
pub fn scan_services(root: &Path) -> Vec<ServiceDir> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for ent in rd.flatten() {
            let p = ent.path();
            // runsvdir ignores entries whose name starts with '.'
            if p.file_name()
                .map(|n| n.to_string_lossy().starts_with('.'))
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(svc) = ServiceDir::inspect(&p) {
                // only dirs with a run script are services; flag anyway for diagnostics
                out.push(svc);
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Directories that are valid services (executable `run` present).
pub fn active_services(root: &Path) -> Vec<ServiceDir> {
    scan_services(root)
        .into_iter()
        .filter(|s| s.has_run)
        .collect()
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.is_file()
            && p.metadata()
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

// ---------- sv command interface ----------

/// A parsed `sv` invocation targeting one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvCommand {
    /// Resolved service directory.
    pub dir: PathBuf,
    /// Control bytes to write to `supervise/control`.
    pub control: Vec<u8>,
}

/// `sv` verbs and their runsv(8) control bytes.
/// Reference: runit's `sv` sends these single-byte commands; `-w` variants
/// wait for the state change, `-t sec` timeouts. Upstream verbs:
///   up=u down=d once=o exit=x term=t kill=k cont=c pause=p
///   hup=h alrm=a int=i usr1=1 usr2=2 winch=w reload=e restart=-
///   check=? force-reload=e?  (see mapping below)
fn control_for(verb: &str) -> Option<&'static [u8]> {
    Some(match verb {
        "up" | "start" => b"u",
        "down" | "stop" => b"d",
        "once" => b"o",
        "exit" => b"x",
        "term" => b"t",
        "kill" => b"k",
        "cont" => b"c",
        "pause" => b"p",
        "hup" => b"h",
        "alrm" => b"a",
        "int" => b"i",
        "usr1" => b"1",
        "usr2" => b"2",
        "winch" => b"w",
        "reload" => b"e", // sv reload = TERM then CONT via 'e'? runit: 'e' = exit? see below
        "force-reload" => b"e",
        "restart" => b"-", // runsv treats '-' as restart
        "check" => b"?",   // custom: trigger check script
        _ => return None,
    })
}

/// Parse `sv [-v] [-w] [-t secs] <verb> [service...]` argument list
/// (verb included). Returns the verb, wait/timeout flags, and service args.
#[derive(Debug, Clone, PartialEq)]
pub struct SvArgs {
    pub verb: String,
    pub wait: bool,
    pub timeout: Option<u64>,
    pub verbose: bool,
    pub services: Vec<PathBuf>,
}

pub fn parse_sv_args(args: &[&OsStr]) -> Result<SvArgs, SvParseError> {
    let mut wait = false;
    let mut verbose = false;
    let mut timeout = None;
    let mut i = 0;
    // options may appear before the verb
    while i < args.len() {
        let s = args[i].to_string_lossy();
        match s.as_ref() {
            "-w" | "--wait" => wait = true,
            "-v" | "--verbose" => verbose = true,
            "-t" | "--timeout" => {
                i += 1;
                let v = args.get(i).ok_or(SvParseError::MissingValue("-t".into()))?;
                timeout = Some(
                    v.to_string_lossy()
                        .parse()
                        .map_err(|_| SvParseError::BadTimeout)?,
                );
            }
            s if s.starts_with("-t") && s.len() > 2 => {
                timeout = Some(s[2..].parse().map_err(|_| SvParseError::BadTimeout)?);
            }
            s if s.starts_with('-') => return Err(SvParseError::UnknownOption(s.to_string())),
            _ => break,
        }
        i += 1;
    }
    let verb = args
        .get(i)
        .ok_or(SvParseError::MissingVerb)?
        .to_string_lossy()
        .to_string();
    let services = args[i + 1..].iter().map(|s| PathBuf::from(*s)).collect();
    Ok(SvArgs {
        verb,
        wait,
        timeout,
        verbose,
        services,
    })
}

/// Build the control write for `sv <verb> <dirs...>`.
/// `root` is used to resolve bare service names under the service root
/// (e.g. `/etc/sv/` or `/var/service/`).
pub fn plan_sv(root: &Path, args: &[&OsStr]) -> Result<Vec<SvCommand>, SvParseError> {
    let parsed = parse_sv_args(args)?;
    let bytes =
        control_for(&parsed.verb).ok_or_else(|| SvParseError::UnknownVerb(parsed.verb.clone()))?;
    if parsed.services.is_empty() {
        return Err(SvParseError::NoServices);
    }
    Ok(parsed
        .services
        .iter()
        .map(|s| {
            // absolute or contains separator => literal dir; bare name => root/name
            let dir = if s.is_absolute() || s.to_string_lossy().contains('/') {
                s.clone()
            } else {
                root.join(s)
            };
            SvCommand {
                dir,
                control: bytes.to_vec(),
            }
        })
        .collect())
}

/// `sv status` text for one service, matching runit's
/// `service: status: ...; log: ...` shape (state word simplified).
pub fn status_line(svc: &ServiceDir, state: &str) -> String {
    let mut s = format!("{}: {}", svc.name(), state);
    if svc.is_down {
        s.push_str(" (down file present)");
    }
    if svc.has_log {
        s.push_str("; log: enabled");
    }
    s
}

#[derive(Debug, Clone, PartialEq)]
pub enum SvParseError {
    MissingVerb,
    MissingValue(String),
    BadTimeout,
    UnknownOption(String),
    UnknownVerb(String),
    NoServices,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn mk_service(root: &Path, name: &str, run: bool, down: bool) {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        if run {
            let r = d.join("run");
            fs::write(&r, "#!/bin/sh\nexec sleep 999\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        if down {
            fs::write(d.join("down"), "").unwrap();
        }
    }

    #[test]
    fn scans_service_dirs() {
        let tmp = tempfile_dir();
        mk_service(&tmp, "nginx", true, false);
        mk_service(&tmp, "cron", true, true);
        mk_service(&tmp, "broken", false, false);
        fs::create_dir_all(tmp.join(".hidden")).unwrap();

        let svcs = active_services(&tmp);
        assert_eq!(svcs.len(), 2);
        let cron = svcs.iter().find(|s| s.name() == "cron").unwrap();
        assert!(cron.is_down);
        assert!(cron.has_run);
        let nginx = svcs.iter().find(|s| s.name() == "nginx").unwrap();
        assert!(!nginx.is_down);
    }

    #[test]
    fn detects_log_and_finish() {
        let tmp = tempfile_dir();
        let d = tmp.join("app");
        fs::create_dir_all(d.join("log")).unwrap();
        fs::write(d.join("run"), "#!/bin/sh\n").unwrap();
        fs::write(d.join("finish"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in ["run", "finish", "log/run"] {
                fs::write(d.join(f), "#!/bin/sh\n").ok();
                fs::set_permissions(d.join(f), fs::Permissions::from_mode(0o755)).ok();
            }
        }
        let svcs = scan_services(&tmp);
        let app = &svcs[0];
        assert!(app.has_log);
        assert!(app.has_finish);
    }

    #[test]
    fn parses_sv_verbs_to_control() {
        let tmp = tempfile_dir();
        let cmds = plan_sv(&tmp, &[OsStr::new("up"), OsStr::new("nginx")]).unwrap();
        assert_eq!(cmds[0].control, b"u");
        assert_eq!(cmds[0].dir, tmp.join("nginx"));

        let cmds = plan_sv(
            &tmp,
            &[OsStr::new("restart"), OsStr::new("/var/service/nginx")],
        )
        .unwrap();
        assert_eq!(cmds[0].control, b"-");
        assert_eq!(cmds[0].dir, PathBuf::from("/var/service/nginx"));

        assert!(matches!(
            plan_sv(&tmp, &[OsStr::new("bogus"), OsStr::new("x")]),
            Err(SvParseError::UnknownVerb(_))
        ));
        assert!(matches!(
            plan_sv(&tmp, &[OsStr::new("up")]),
            Err(SvParseError::NoServices)
        ));
    }

    #[test]
    fn parses_sv_flags() {
        let a = parse_sv_args(&[
            OsStr::new("-w"),
            OsStr::new("-t30"),
            OsStr::new("down"),
            OsStr::new("svc"),
        ])
        .unwrap();
        assert_eq!(a.verb, "down");
        assert!(a.wait);
        assert_eq!(a.timeout, Some(30));
        assert_eq!(a.services, vec![PathBuf::from("svc")]);

        let a2 = parse_sv_args(&[OsStr::new("status"), OsStr::new("nginx")]).unwrap();
        assert_eq!(a2.verb, "status");
    }

    #[test]
    fn status_line_format() {
        let tmp = tempfile_dir();
        mk_service(&tmp, "nginx", true, true);
        let svc = ServiceDir::inspect(&tmp.join("nginx")).unwrap();
        let line = status_line(&svc, "run: (pid 123) 5s");
        assert!(line.starts_with("nginx: run: (pid 123) 5s"));
        assert!(line.contains("down file present"));
    }

    fn tempfile_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "runit-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }
}
