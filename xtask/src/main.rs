use std::process::ExitCode;

fn main() -> ExitCode {
    xtask::entry(std::env::args_os())
}

#[cfg(test)]
mod tests {
    #[test]
    fn main_runs_the_entry_point_and_never_panics_on_foreign_arguments() {
        let _ = super::main();
    }
}
