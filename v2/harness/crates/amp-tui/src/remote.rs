//! The chat's side of the remote link (#2373): [`ShellRemote`] is the
//! [`amp_core::remote::RemoteHost`] a [`crate::Shell`] hands out with [`crate::Shell::remote_host`].
//! Its calls travel to the shell over the shell's own message channel and are applied in
//! [`crate::Shell::poll`] (the terminal loop's tick), so the shell stays single-owner.

use std::sync::{Arc, Mutex};

use amp_core::chat_event::PromptOrigin;
use amp_core::remote::{
    AttachedStart, HostStatus, RemoteHost, SlashOutcome, envelope::CommandsBody,
    uploads::PromptAttachment,
};
use rpi_ai::{
    Model,
    types::{ImageContent, InputModality},
};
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
    /// [`RemoteCall::Start`] for a prompt naming uploads (5.9.5, AMP #6316): the model gets the
    /// path lines and, when it takes image input, the images; the transcript shows the text
    /// and lists the attachments. The reply comes once the run has decided which images it
    /// shows (`started: false` right away when the run can't start).
    StartAttached {
        prompt_id: String,
        text: String,
        origin: PromptOrigin,
        attachments: Vec<PromptAttachment>,
        reply: oneshot::Sender<AttachedStart>,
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

    fn start_prompt_with_attachments(
        &self,
        prompt_id: String,
        text: String,
        origin: PromptOrigin,
        attachments: Vec<PromptAttachment>,
    ) -> BoxFuture<'static, AttachedStart> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(RemoteCall::StartAttached {
            prompt_id,
            text,
            origin,
            attachments,
            reply,
        });
        Box::pin(async move {
            if !sent {
                return AttachedStart::default();
            }
            rx.await.unwrap_or_default()
        })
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

/// The images among `attachments` the model gets as images (5.9.5, AMP #6316), and the names of
/// the image attachments it gets as a path only: all of them when `model` takes no image input;
/// otherwise those whose file can't be read or decoded, or no longer holds the image type it was
/// sniffed as. An image past the provider limits is scaled down as rpi's read tool does
/// ([`rpi_tools::image_processing::prepare_inline_image`]), and is not shown when it can't be.
/// Non-image attachments are neither: their path line is all they ever get.
pub async fn model_images(
    model: Option<&Model>,
    attachments: &[PromptAttachment],
) -> (Vec<ImageContent>, Vec<String>) {
    let takes_images = model.is_some_and(|m| m.input.contains(&InputModality::Image));
    let mut images = Vec::new();
    let mut not_shown = Vec::new();
    for a in attachments.iter().filter(|a| a.info.image) {
        let shown = match a.image_mime {
            Some(mime) if takes_images => read_image(a.path.clone(), mime).await,
            _ => None,
        };
        match shown {
            Some(img) => images.push(img),
            None => not_shown.push(a.info.name.clone()),
        }
    }
    (images, not_shown)
}

/// The file at `path` ready for the model, when it still is an image of type `mime`.
async fn read_image(path: std::path::PathBuf, mime: &'static str) -> Option<ImageContent> {
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(path).ok()?;
        if amp_core::remote::uploads::sniff_image(&bytes) != Some(mime) {
            return None;
        }
        let ready = rpi_tools::image_processing::prepare_inline_image(&bytes).ok()?;
        Some(ImageContent {
            kind: Default::default(),
            data: ready.data,
            mime_type: ready.mime_type,
        })
    })
    .await
    .ok()
    .flatten()
}
