//! The chat's side of the remote link (#2373): [`ShellRemote`] is the
//! [`amp_core::remote::RemoteHost`] a [`crate::Shell`] hands out with [`crate::Shell::remote_host`].
//! Its calls travel to the shell over the shell's own message channel and are applied in
//! [`crate::Shell::poll`] (the terminal loop's tick), so the shell stays single-owner.

use std::sync::{Arc, Mutex};

use amp_core::chat_event::PromptOrigin;
use amp_core::remote::{HostStatus, RemoteHost, SlashOutcome, envelope::CommandsBody};
use tokio::sync::oneshot;

use crate::shell::RemoteSender;

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// How long the link waits for a remote `slash` command's output (#6266).
const SLASH_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long the link waits for AMP to take a remote answer (5.9.4, #6272): the shell's own
/// `amp_answer_question` bound plus the queue's grace.
const ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(45);

/// One call from the remote link.
#[derive(Debug)]
pub enum RemoteCall {
    /// Start `text` as a user turn now (never a slash command); `false` while a run is busy.
    Start {
        prompt_id: String,
        text: String,
        origin: PromptOrigin,
        reply: oneshot::Sender<bool>,
    },
    /// Stop the running reply, as Esc / `/abort` do: it drops the queued prompts, here and in the
    /// link; what it does to workers depends on the dispatch mode (AMP #2858).
    Stop { reply: oneshot::Sender<()> },
    /// Run a remote `slash` command as if typed (5.9.2, #6266), its output captured. The link
    /// has already checked the name and the argument form against the allowlist.
    Slash {
        name: String,
        args: Option<String>,
        device_name: String,
        reply: oneshot::Sender<SlashOutcome>,
    },
    /// Answer ticket `task_id`'s question in AMP (`amp_answer_question`, as `/questions` does)
    /// for a paired device (5.9.4, #6272). The link has already checked that it is an open,
    /// answerable ticket question and built the answer text.
    Answer {
        task_id: i64,
        answer: String,
        device_name: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

/// The shell as the remote link sees it.
pub struct ShellRemote {
    tx: RemoteSender,
    status: Arc<Mutex<HostStatus>>,
}

impl ShellRemote {
    pub(crate) fn new(tx: RemoteSender, status: Arc<Mutex<HostStatus>>) -> Self {
        Self { tx, status }
    }
}

impl RemoteHost for ShellRemote {
    fn start_prompt(
        &self,
        prompt_id: String,
        text: String,
        origin: PromptOrigin,
    ) -> BoxFuture<'static, bool> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(RemoteCall::Start {
            prompt_id,
            text,
            origin,
            reply,
        });
        Box::pin(async move { sent && rx.await.unwrap_or(false) })
    }

    fn stop(&self) -> BoxFuture<'static, ()> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(RemoteCall::Stop { reply });
        Box::pin(async move {
            if sent {
                let _ = rx.await;
            }
        })
    }

    fn commands(&self) -> CommandsBody {
        amp_core::remote::remote_commands()
    }

    fn run_slash(
        &self,
        name: String,
        args: Option<String>,
        device_name: String,
    ) -> BoxFuture<'static, SlashOutcome> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(RemoteCall::Slash {
            name,
            args,
            device_name,
            reply,
        });
        Box::pin(async move {
            if !sent {
                return SlashOutcome::Refused(amp_core::remote::envelope::Code::UnknownCommand);
            }
            match tokio::time::timeout(SLASH_WAIT, rx).await {
                Ok(Ok(outcome)) => outcome,
                // A shell that drops the call (it is closing) ran nothing.
                Ok(Err(_)) => {
                    SlashOutcome::Refused(amp_core::remote::envelope::Code::UnknownCommand)
                }
                // The link isn't held up by a slow command (an MCP health check): it ran, and
                // what it prints later shows at the laptop.
                Err(_) => SlashOutcome::Done(Some(format!(
                    "no answer within {} s; it may still finish at the laptop",
                    SLASH_WAIT.as_secs()
                ))),
            }
        })
    }

    fn answer(
        &self,
        task_id: i64,
        answer: String,
        device_name: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(RemoteCall::Answer {
            task_id,
            answer,
            device_name,
            reply,
        });
        Box::pin(async move {
            if !sent {
                return Err("the chat is closing".into());
            }
            match tokio::time::timeout(ANSWER_WAIT, rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err("the chat is closing".into()),
                Err(_) => Err("AMP did not answer in time".into()),
            }
        })
    }

    fn status(&self) -> HostStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}
