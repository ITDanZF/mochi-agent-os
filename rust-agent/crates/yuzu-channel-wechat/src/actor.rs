//! Single-Writer UI Actor serializing ALL X11 window operations (captures, clicks,
//! Ctrl+F chat switches, and clipboard pastes) with strict priority (`High` sends preempt `Low` scans).
//! Physically eliminates cross-chat misrouting from concurrent UI access.

use anyhow::{anyhow, Result};
use std::path::PathBuf;
use tokio::sync::{mpsc, oneshot};

pub enum UiJob<S, R> {
    Scan {
        reply: oneshot::Sender<Result<S>>,
    },
    ClickAndScan {
        rel_x: i32,
        rel_y: i32,
        reply: oneshot::Sender<Result<S>>,
    },
    InspectTarget {
        target: String,
        reply: oneshot::Sender<Result<S>>,
    },
    FitWindow {
        reply: oneshot::Sender<Result<String>>,
    },
    AtomicSend {
        target: String,
        bubbles: Vec<String>,
        attachments: Vec<PathBuf>,
        voice_wav_path: Option<PathBuf>,
        voice_duration_secs: Option<f32>,
        reply: oneshot::Sender<Result<R>>,
    },
}

#[derive(Clone)]
pub struct UiActorHandle<S, R> {
    high_tx: mpsc::Sender<UiJob<S, R>>,
    low_tx: mpsc::Sender<UiJob<S, R>>,
}

impl<S, R> UiActorHandle<S, R>
where
    S: Send + 'static,
    R: Send + 'static,
{
    pub fn spawn<F, Fut>(mut executor: F) -> Self
    where
        F: FnMut(UiJob<S, R>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (high_tx, mut high_rx) = mpsc::channel::<UiJob<S, R>>(32);
        let (low_tx, mut low_rx) = mpsc::channel::<UiJob<S, R>>(16);

        tokio::spawn(async move {
            loop {
                let job = tokio::select! {
                    biased;
                    maybe_hi = high_rx.recv() => {
                        match maybe_hi {
                            Some(j) => j,
                            None => break,
                        }
                    }
                    maybe_lo = low_rx.recv() => {
                        match maybe_lo {
                            Some(j) => j,
                            None => break,
                        }
                    }
                };
                executor(job).await;
            }
        });

        Self { high_tx, low_tx }
    }

    pub async fn scan(&self) -> Result<S> {
        let (tx, rx) = oneshot::channel();
        self.low_tx
            .send(UiJob::Scan { reply: tx })
            .await
            .map_err(|_| anyhow!("UiActor 已关闭"))?;
        rx.await.map_err(|_| anyhow!("UiActor 响应中断"))?
    }

    pub async fn click_and_scan(&self, rel_x: i32, rel_y: i32) -> Result<S> {
        let (tx, rx) = oneshot::channel();
        self.low_tx
            .send(UiJob::ClickAndScan { rel_x, rel_y, reply: tx })
            .await
            .map_err(|_| anyhow!("UiActor 已关闭"))?;
        rx.await.map_err(|_| anyhow!("UiActor 响应中断"))?
    }

    pub async fn inspect_target(&self, target: String) -> Result<S> {
        let (tx, rx) = oneshot::channel();
        self.high_tx
            .send(UiJob::InspectTarget { target, reply: tx })
            .await
            .map_err(|_| anyhow!("UiActor 已关闭"))?;
        rx.await.map_err(|_| anyhow!("UiActor 响应中断"))?
    }

    pub async fn fit_window(&self) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.high_tx
            .send(UiJob::FitWindow { reply: tx })
            .await
            .map_err(|_| anyhow!("UiActor 已关闭"))?;
        rx.await.map_err(|_| anyhow!("UiActor 响应中断"))?
    }

    pub async fn atomic_send(
        &self,
        target: String,
        bubbles: Vec<String>,
        attachments: Vec<PathBuf>,
        voice_wav_path: Option<PathBuf>,
        voice_duration_secs: Option<f32>,
    ) -> Result<R> {
        let (tx, rx) = oneshot::channel();
        self.high_tx
            .send(UiJob::AtomicSend {
                target,
                bubbles,
                attachments,
                voice_wav_path,
                voice_duration_secs,
                reply: tx,
            })
            .await
            .map_err(|_| anyhow!("UiActor 已关闭"))?;
        rx.await.map_err(|_| anyhow!("UiActor 响应中断"))?
    }
}
