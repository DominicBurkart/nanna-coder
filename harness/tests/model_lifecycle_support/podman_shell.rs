use crate::podman_scratch::*;
use std::fs;
use std::path::Path;
use std::process::Command;

pub(crate) fn stat_fields(pid: i32) -> Option<Vec<String>> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    Some(rest.split_whitespace().map(str::to_string).collect())
}

pub(crate) fn gone_or_zombie(pid: i32) -> bool {
    stat_fields(pid).is_none_or(|fields| matches!(fields[0].as_str(), "Z" | "X"))
}

impl Scratch {
    pub(crate) fn text(&self, name: &str) -> String {
        self.path(name).to_str().unwrap().to_string()
    }
}

pub(crate) fn real_sleep() -> String {
    which::which("sleep")
        .expect("sleep is installed")
        .to_str()
        .unwrap()
        .to_string()
}

pub(crate) fn write_executable(path: &Path, body: &str) {
    let written = Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"")
        .arg("write")
        .arg(body)
        .arg(path)
        .status()
        .unwrap();
    assert!(written.success());
}
