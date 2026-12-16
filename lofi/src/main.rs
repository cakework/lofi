mod cli;
mod explain_view;
mod print;
mod print_stream;
mod print_summary;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    lofi_types::memory::limit_allocator_arenas();

    // The TUI owns the alternate screen, so tracing stays opt-in to avoid
    // interleaving log output with rendered frames.
    if std::env::var_os("RUST_LOG").is_some() {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }

    cli::run_cli().await
}
