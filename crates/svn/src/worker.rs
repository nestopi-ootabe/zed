fn main() -> anyhow::Result<()> {
    #[cfg(all(windows, target_pointer_width = "64"))]
    return svn::run_worker();
    #[cfg(not(all(windows, target_pointer_width = "64")))]
    anyhow::bail!("The SVN worker requires 64-bit Windows")
}
