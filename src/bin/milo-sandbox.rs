use anyhow::Result;

fn main() -> Result<()> {
    milo::sandbox::local::run_child_from_env()
}
