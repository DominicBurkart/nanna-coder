fn main() -> std::process::ExitCode {
    nanna::conflict::cli::main()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_entry_point_reports_status_2_outside_a_repository_root() {
        assert_eq!(
            format!("{:?}", super::main()),
            format!("{:?}", std::process::ExitCode::from(2))
        );
    }
}
