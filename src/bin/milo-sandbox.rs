use anyhow::Result;

fn main() -> Result<()> {
    milo::sandbox::run_child_from_env()
}
