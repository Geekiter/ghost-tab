use serde_json::Value;
use tokio::io::BufReader;
use tokio::sync::mpsc;

use ghost_tab::engine::{Engine, WorkerEvent};
use ghost_tab::fim::FimClient;
use ghost_tab::log_error;
use ghost_tab::rpc::{read_message, write_message, RpcSender};

#[tokio::main]
async fn main() {
    let fim = match FimClient::new() {
        Ok(c) => c,
        Err(e) => {
            log_error!("failed to initialize HTTP client: {e}");
            std::process::exit(1);
        }
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = out_rx.recv().await {
            if write_message(&mut stdout, &msg).await.is_err() {
                break;
            }
        }
    });

    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Value>();
    let _reader_task = tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        while let Ok(Some(msg)) = read_message(&mut stdin).await {
            if in_tx.send(msg).is_err() {
                break;
            }
        }
    });

    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel::<WorkerEvent>();
    let mut engine = Engine::new(RpcSender::new(out_tx), fim, worker_tx);

    loop {
        let sleep_until = engine.next_trigger_deadline();

        tokio::select! {
            maybe_msg = in_rx.recv() => {
                match maybe_msg {
                    Some(msg) => {
                        engine.handle_message(msg);
                        if engine.should_exit() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            maybe_worker = worker_rx.recv() => {
                if let Some(ev) = maybe_worker {
                    engine.handle_worker_event(ev);
                }
            }
            _ = async {
                match sleep_until {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                engine.fire_pending_trigger();
            }
        }
    }

    engine.cancel_in_flight();
    drop(engine);
    let _ = writer_task.await;

    // `tokio::io::stdin()` uses a blocking pool thread that won't unwind until EOF;
    // exit explicitly once all outbound RPC frames have been flushed.
    std::process::exit(0);
}
