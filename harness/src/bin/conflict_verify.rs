fn main() -> std::process::ExitCode {
    nanna::conflict::cli::main()
}

#[cfg(test)]
mod tests {
    use std::io::sink;
    use std::process::ExitCode;

    #[test]
    fn the_entry_point_exits_as_run_does_for_the_process_arguments() {
        let expected = nanna::conflict::cli::run(std::env::args_os(), &mut sink(), &mut sink());
        assert_eq!(
            format!("{:?}", super::main()),
            format!("{:?}", ExitCode::from(expected))
        );
    }
}
