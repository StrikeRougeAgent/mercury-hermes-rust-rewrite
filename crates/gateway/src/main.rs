use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    // SAFETY: this is the binary entry point, before any runtime, plugin or worker starts.
    unsafe { mercury_gateway::capture_report_environment(true) };
    #[cfg(feature = "acp")]
    if let Some("acp") = std::env::args().nth(1).as_deref() {
        return tokio::runtime::Runtime::new()?.block_on(mercury_acp_plugin::serve(
            std::env::args().skip(2),
            async |root, client| {
                let owner = mercury_gateway::owner::discover(root)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Start the local profile gateway first"))?;
                anyhow::ensure!(owner.is_native(), "ACP requires a native profile gateway");
                owner.connect(client).await
            },
        ));
    }
    #[cfg(feature = "management")]
    if let Some("management") = std::env::args().nth(1).as_deref() {
        mercury_management_plugin::run(std::env::args().skip(2))?;
        return Ok(ExitCode::SUCCESS);
    }
    mercury_gateway::run()
}
