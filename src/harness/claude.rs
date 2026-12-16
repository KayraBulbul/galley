use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::config::ResolvedProvider;
use crate::harness::{HarnessCommand, HarnessEvent, HarnessStatus};

pub async fn run_claude_actor(
    _cwd: PathBuf,
    provider: ResolvedProvider,
    mut cmd_rx: mpsc::UnboundedReceiver<HarnessCommand>,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
) {
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            HarnessCommand::Shutdown => break,
            HarnessCommand::Connect => {
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                    agent_name: provider.display_name.clone(),
                }));
            }
            _ => {}
        }
    }
}
