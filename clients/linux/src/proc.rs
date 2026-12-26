//! Process identity on Linux: a pid plus its start time from /proc, so a
//! reused pid never passes as the bound target.

use std::time::Duration;

use freefall_client_core::privacy::ProcessProbe;

/// Field 22 (starttime, clock ticks since boot) of /proc/<pid>/stat. The
/// command name (field 2) is in parentheses and may hold spaces or ')', so
/// parse after the last ')'.
pub fn start_time_from_stat(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // rest starts at field 3 (state); starttime is field 22, so index 19 here.
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Reads /proc on Linux; on other systems it knows no process.
pub struct ProcProbe;

impl ProcessProbe for ProcProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        if cfg!(target_os = "linux") {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .as_deref()
                .and_then(start_time_from_stat)
        } else {
            None
        }
    }
}

/// The "some" total of /proc/pressure/cpu, in microseconds: how long at least
/// one program had to wait for a free processor.
pub fn processor_waits_from_pressure(pressure: &str) -> Option<Duration> {
    let some = pressure.lines().find(|line| line.starts_with("some "))?;
    let total = some.split_whitespace().find_map(|w| w.strip_prefix("total="))?;
    Some(Duration::from_micros(total.parse().ok()?))
}

/// None: a kernel without pressure figures (before 4.20, or left out).
pub fn processor_waits() -> Option<Duration> {
    processor_waits_from_pressure(&std::fs::read_to_string("/proc/pressure/cpu").ok()?)
}

/// The names a process answers to for `--private`: /proc/PID/comm and the
/// file name of /proc/PID/exe. Empty off Linux.
pub fn names(pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    if !cfg!(target_os = "linux") {
        return out;
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        out.push(comm.trim().to_string());
    }
    if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(name) = exe_name(&exe.to_string_lossy())
        && !out.contains(&name)
    {
        out.push(name);
    }
    out.retain(|n| !n.is_empty());
    out
}

/// File name of an executable path; drops the " (deleted)" suffix /proc adds.
pub fn exe_name(path: &str) -> Option<String> {
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    path.rsplit('/').next().filter(|n| !n.is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_programs_waited_for_a_processor_is_read_or_unknown() {
        let read = processor_waits_from_pressure;
        let two = "some avg10=0.28 avg60=18.14 avg300=16.15 total=3658032828\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=7\n";
        assert_eq!(read(two), Some(Duration::from_micros(3_658_032_828)));
        assert_eq!(read("some avg10=0.00 total=0"), Some(Duration::ZERO));
        for odd in [
            "",
            "full avg10=0.00 total=7",
            "some avg10=0.28",
            "some total=-1",
            "some total=x",
        ] {
            assert_eq!(read(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn exe_names() {
        assert_eq!(exe_name("/usr/bin/gedit"), Some("gedit".into()));
        assert_eq!(exe_name("/opt/app/bin/app (deleted)"), Some("app".into()));
        assert_eq!(exe_name("/"), None);
    }

    #[test]
    fn parses_start_time_even_with_odd_command_names() {
        let stat = "4242 (my app) (x)) S 1 4242 4242 0 -1 4194560 1000 0 0 0 12 3 0 0 20 0 4 0 987654 123456789 2000";
        assert_eq!(start_time_from_stat(stat), Some(987654));
        assert_eq!(start_time_from_stat("garbage"), None);
        assert_eq!(start_time_from_stat("1 (x) S 1 2"), None);
    }
}
