use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::Notify;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::{ProgressSink, Scope, Stage};
use koharu_scene::EntityId;
use koharu_translator::ProviderSecrets;

#[derive(Clone, Debug)]
pub struct InpaintingMask {
    pub page: EntityId,
    pub png: Arc<[u8]>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, Type)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Operation {
    #[default]
    Full,
    Through {
        stage: Stage,
    },
    Only {
        stage: Stage,
    },
    Stages {
        stages: Vec<Stage>,
    },
}

impl Operation {
    pub(crate) fn stages(&self) -> Result<Vec<Stage>> {
        let stages = match self {
            Self::Full => Stage::ALL.to_vec(),
            Self::Through {
                stage: Stage::Detection,
            } => vec![Stage::Detection],
            Self::Through { stage: Stage::Ocr } => vec![Stage::Detection, Stage::Ocr],
            Self::Through {
                stage: Stage::Translation,
            } => {
                vec![Stage::Detection, Stage::Ocr, Stage::Translation]
            }
            Self::Through {
                stage: Stage::Inpainting,
            } => vec![Stage::Detection, Stage::Inpainting],
            Self::Only { stage } => vec![*stage],
            Self::Stages { stages } => Stage::ALL
                .into_iter()
                .filter(|stage| stages.contains(stage))
                .collect(),
        };
        if stages.is_empty() {
            bail!("at least one pipeline stage must be selected");
        }
        Ok(stages)
    }
}

#[derive(Clone)]
pub struct Request {
    pub operation: Operation,
    pub scope: Scope,
    pub stop: StopToken,
    pub progress: Option<ProgressSink>,
    pub inpainting_mask: Option<InpaintingMask>,
    /// The provider credentials this one task may use. They arrive with the
    /// request, travel into the task subprocess, and go away when the task
    /// stops; nothing in the pipeline writes them to disk.
    pub secrets: ProviderSecrets,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            operation: Operation::Full,
            scope: Scope::Project,
            stop: StopToken::default(),
            progress: None,
            inpainting_mask: None,
            secrets: ProviderSecrets::default(),
        }
    }
}

#[derive(Clone, Default)]
pub struct StopToken(Arc<StopState>);

#[derive(Default)]
struct StopState {
    stopped: AtomicBool,
    notify: Notify,
}

impl StopToken {
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    #[must_use]
    pub fn stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }

    /// Resolves when [`Self::stop`] has been called.
    ///
    /// A task subprocess waits on this so a cancellation in the parent reaches
    /// the child, which has its own flag.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.armed();
            if self.stopped() {
                return;
            }
            notified.await;
        }
    }

    /// Returns a notification future that is registered before the caller
    /// reads [`Self::stopped`].
    ///
    /// `Notify::notified` joins the waiter list on its first poll, so the waiter
    /// order this wait depends on is otherwise implicit: `enable` puts the
    /// waiter in the list here, before the flag is read, instead of leaving the
    /// registration to whichever poll happens to come next.
    fn armed(&self) -> std::pin::Pin<Box<tokio::sync::futures::Notified<'_>>> {
        let mut notified = Box::pin(self.0.notify.notified());
        notified.as_mut().enable();
        notified
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    #[tokio::test]
    async fn a_stop_before_the_wait_still_resolves_it() {
        let stop = StopToken::default();
        stop.stop();
        tokio::time::timeout(Duration::from_secs(1), stop.cancelled())
            .await
            .expect("a stopped token must resolve immediately");
    }

    /// A signal that lands between arming and the first poll must still wake the
    /// waiter. `notify_waiters` leaves no permit behind, so this only holds
    /// because the waiter is registered before the signal is sent.
    #[tokio::test]
    async fn arming_before_the_signal_keeps_the_wakeup() {
        let stop = StopToken::default();
        let armed = stop.armed();
        stop.stop();
        tokio::time::timeout(Duration::from_secs(1), armed)
            .await
            .expect("an armed waiter must see a signal sent before its first poll");
    }

    #[tokio::test]
    async fn every_waiter_of_one_token_wakes() {
        let stop = StopToken::default();
        let waiters = (0..4)
            .map(|_| {
                let stop = stop.clone();
                tokio::spawn(async move { stop.cancelled().await })
            })
            .collect::<Vec<_>>();
        tokio::task::yield_now().await;
        stop.stop();
        for waiter in waiters {
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("every waiter must wake")
                .unwrap();
        }
    }

    /// A cancellation that races the wait must never be lost: every interleaving
    /// of `stop()` and `cancelled()` has to resolve.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancellation_racing_the_wait_is_never_lost() {
        for _ in 0..500 {
            let stop = StopToken::default();
            let waiter = {
                let stop = stop.clone();
                tokio::spawn(async move { stop.cancelled().await })
            };
            tokio::spawn({
                let stop = stop.clone();
                async move { stop.stop() }
            });
            tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("a racing cancellation must wake the waiter")
                .unwrap();
        }
    }
}
