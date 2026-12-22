use std::process::ExitCode;

fn main() -> ExitCode {
    xtask::entry(std::env::args_os())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_entry_point_never_panics_on_missing_arguments() {
        let _ = xtask::entry(["xtask"]);
    }
}
