#[cfg(windows)]
#[tokio::main]
async fn main() {
    statime_windows::daemon::main().await;
}

#[cfg(not(windows))]
fn main() {
    eprintln!("statime-windows only supports windows, use statime-linux on linux instead");
    std::process::exit(1);
}
