use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub success: bool,
    pub output: String,
}

pub trait Runner {
    fn run(&self, program: &str, args: &[String]) -> Outcome;
}

pub struct ProcessRunner;

impl Runner for ProcessRunner {
    fn run(&self, program: &str, args: &[String]) -> Outcome {
        match Command::new(program).args(args).output() {
            Ok(done) => {
                let mut output = String::from_utf8_lossy(&done.stdout).into_owned();
                output.push_str(&String::from_utf8_lossy(&done.stderr));
                Outcome {
                    success: done.status.success(),
                    output,
                }
            }
            Err(error) => Outcome {
                success: false,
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

pub fn run_all(runner: &dyn Runner, gates: &[Gate]) -> Vec<GateResult> {
    gates
        .iter()
        .map(|gate| {
            let outcome = runner.run(gate.program, &gate.args);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        failing: &'static [&'static str],
        calls: RefCell<Vec<String>>,
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[String]) -> Outcome {
            let line = format!("{program} {}", args.join(" "));
            let success = !self.failing.iter().any(|f| args.contains(&f.to_string()));
            self.calls.borrow_mut().push(line.clone());
            Outcome {
                success,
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
        let results = run_all(&fake, &release_gates(Path::new("db")));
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
        assert!(all_passed(&run_all(&fake, &release_gates(Path::new("db")))));
        assert!(all_passed(&[]));
    }

    #[test]
    fn the_process_runner_captures_both_streams_and_the_exit_status() {
        let ok = ProcessRunner.run("sh", &strings(&["-c", "echo out; echo err >&2"]));
        assert!(ok.success);
        assert!(ok.output.contains("out") && ok.output.contains("err"));
        let failed = ProcessRunner.run("sh", &strings(&["-c", "echo nope; exit 3"]));
        assert!(!failed.success);
        assert!(failed.output.contains("nope"));
    }

    #[test]
    fn the_process_runner_reports_a_program_that_cannot_start() {
        let missing = ProcessRunner.run("nanna-no-such-program", &[]);
        assert!(!missing.success);
        assert!(missing
            .output
            .starts_with("cannot run nanna-no-such-program"));
    }
}
