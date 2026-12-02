pub struct HumanAuthority(());

impl std::fmt::Debug for HumanAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HumanAuthority")
    }
}

#[cfg(test)]
pub(crate) fn test_authority() -> HumanAuthority {
    HumanAuthority(())
}
