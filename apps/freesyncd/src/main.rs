mod daemon;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    {
        // The root future runs on the main thread. Keep Cocoa's foreground
        // application state current, even while worker tasks are busy.
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(16));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let daemon = daemon::run();
        tokio::pin!(daemon);
        loop {
            tokio::select! {
                result = &mut daemon => return result,
                _ = tick.tick() => freesync_platform::NativePlatformServices::poll_desktop_events(),
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    daemon::run().await
}
