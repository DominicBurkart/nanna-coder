use std::io::Write;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub success: bool,
    pub stdout: String,
    pub output: String,
}

pub trait Runner {
    fn run(&self, dir: &Path, program: &str, args: &[String]) -> Outcome;
}

pub struct ProcessRunner;

impl Runner for ProcessRunner {
    fn run(&self, dir: &Path, program: &str, args: &[String]) -> Outcome {
        #[cfg(test)]
        assert!(matches!(program, "sh" | "nanna-no-such-program"));
        let mut command = Command::new(program);
        command.args(args).current_dir(dir);
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
            command.env_remove(name);
        }
        match command.output() {
            Ok(done) => {
                let stdout = String::from_utf8_lossy(&done.stdout).into_owned();
                let mut output = stdout.clone();
                output.push_str(&String::from_utf8_lossy(&done.stderr));
                Outcome {
                    success: done.status.success(),
                    stdout,
                    output,
                }
            }
            Err(error) => Outcome {
                success: false,
                stdout: String::new(),
                output: format!("cannot run {program}: {error}"),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    pub name: &'static str,
    pub program: &'static str,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateResult {
    pub name: &'static str,
    pub passed: bool,
    pub output: String,
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

pub fn release_gates(advisory_db: &Path) -> Vec<Gate> {
    vec![
        Gate {
            name: "deny",
            program: "cargo",
            args: strings(&[
                "deny",
                "--locked",
                "check",
                "advisories",
                "bans",
                "licenses",
                "sources",
            ]),
        },
        Gate {
            name: "audit",
            program: "cargo",
            args: vec![
                "audit".to_string(),
                "--db".to_string(),
                advisory_db.display().to_string(),
            ],
        },
        Gate {
            name: "publish-contract",
            program: "cargo",
            args: strings(&[
                "test",
                "--locked",
                "-p",
                "nanna",
                "--test",
                "publish_contract",
            ]),
        },
        Gate {
            name: "package",
            program: "cargo",
            args: strings(&["package", "--workspace", "--locked"]),
        },
    ]
}

pub fn run_all(runner: &dyn Runner, dir: &Path, gates: &[Gate]) -> Vec<GateResult> {
    gates
        .iter()
        .map(|gate| {
            let outcome = runner.run(dir, gate.program, &gate.args);
            GateResult {
                name: gate.name,
                passed: outcome.success,
                output: outcome.output,
            }
        })
        .collect()
}

pub fn all_passed(results: &[GateResult]) -> bool {
    results.iter().all(|r| r.passed)
}

pub fn check_release(runner: &dyn Runner, dir: &Path, out: &mut dyn Write) -> bool {
    let db = tempfile::tempdir().expect("a temporary directory is available");
    let gates = release_gates(&db.path().join("advisory-db"));
    let results = run_all(runner, dir, &gates);
    for result in &results {
        let verdict = if result.passed { "pass" } else { "FAIL" };
        let _ = writeln!(out, "{verdict} {}", result.name);
        if !result.passed {
            let _ = writeln!(out, "{}", result.output.trim_end());
        }
    }
    all_passed(&results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        failing: &'static [&'static str],
        calls: RefCell<Vec<String>>,
    }

    impl Runner for Fake {
        fn run(&self, _dir: &Path, program: &str, args: &[String]) -> Outcome {
            let line = format!("{program} {}", args.join(" "));
            let success = !self.failing.iter().any(|f| args.contains(&f.to_string()));
            self.calls.borrow_mut().push(line.clone());
            Outcome {
                success,
                stdout: String::new(),
                output: line,
            }
        }
    }

    #[test]
    fn the_release_gates_cover_deny_audit_the_contract_and_packaging() {
        let gates = release_gates(Path::new("/var/tmp/db"));
        let names: Vec<_> = gates.iter().map(|g| g.name).collect();
        assert_eq!(names, ["deny", "audit", "publish-contract", "package"]);
        assert!(gates.iter().all(|g| g.program == "cargo"));
        assert!(gates[0].args.contains(&"--locked".to_string()));
        assert_eq!(
            gates[1].args,
            ["audit", "--db", "/var/tmp/db"].map(String::from)
        );
    }

    #[test]
    fn every_gate_runs_even_after_one_fails_so_the_report_lists_them_all() {
        let fake = Fake {
            failing: &["deny", "package"],
            calls: RefCell::new(vec![]),
        };
        let results = run_all(&fake, Path::new("."), &release_gates(Path::new("db")));
        assert_eq!(fake.calls.borrow().len(), 4);
        let passed: Vec<_> = results.iter().map(|r| (r.name, r.passed)).collect();
        assert_eq!(
            passed,
            [
                ("deny", false),
                ("audit", true),
                ("publish-contract", true),
                ("package", false)
            ]
        );
        assert!(!all_passed(&results));
    }

    #[test]
    fn passing_everything_passes_and_no_gates_pass_vacuously() {
        let fake = Fake {
            failing: &[],
            calls: RefCell::new(vec![]),
        };
        let gates = release_gates(Path::new("db"));
        assert!(all_passed(&run_all(&fake, Path::new("."), &gates)));
        assert!(all_passed(&[]));
    }

    #[test]
    fn the_process_runner_captures_both_streams_and_the_exit_status() {
        let here = Path::new(".");
        let ok = ProcessRunner.run(here, "sh", &strings(&["-c", "echo out; echo err >&2"]));
        assert!(ok.success);
        assert!(ok.output.contains("out") && ok.output.contains("err"));
        assert_eq!(ok.stdout, "out\n");
        let failed = ProcessRunner.run(here, "sh", &strings(&["-c", "echo nope; exit 3"]));
        assert!(!failed.success);
        assert!(failed.output.contains("nope"));
    }

    #[test]
    fn the_process_runner_reports_a_program_that_cannot_start() {
        let missing = ProcessRunner.run(Path::new("."), "nanna-no-such-program", &[]);
        assert!(!missing.success);
        assert!(missing
            .output
            .starts_with("cannot run nanna-no-such-program"));
    }

    #[test]
    fn the_process_runner_runs_in_the_given_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), "").unwrap();
        let listed = ProcessRunner.run(dir.path(), "sh", &strings(&["-c", "ls"]));
        assert_eq!(listed.stdout, "marker\n");
    }
}
