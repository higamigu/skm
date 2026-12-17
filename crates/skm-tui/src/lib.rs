use anyhow::Result;
use skm_core::config::AppPaths;

/// Placeholder TUI entrypoint (full Ratatui dashboard arrives in M2).
pub async fn run_tui(_paths: &AppPaths, _scope: Option<&str>) -> Result<()> {
    anyhow::bail!(
        "Interactive TUI dashboard is scheduled for M2. Use `skm status`, `skm sync`, `skm agents`, or `skm --help`."
    );
}
