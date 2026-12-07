#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    statime_windows::metrics_exporter_main().await
}

#[cfg(not(windows))]
fn main() {
    eprintln!("statime-windows only supports windows, use statime-linux on linux instead");
    std::process::exit(1);
}
