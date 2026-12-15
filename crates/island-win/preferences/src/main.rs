#![windows_subsystem = "windows"]

mod preferences;

use island_win::{Error, preferences as native};

fn main() -> anyhow::Result<()> {
    preferences::start()?;
    Ok(())
}
