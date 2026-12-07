//! AMP #6316 (protocol.md 5.9.5): a remote prompt naming uploads, through the chat's
//! `RemoteHost` (`ShellRemote::start_prompt_with_attachments`) on a real `Shell` and a faux
//! provider. The model gets the `[attached: …]` path lines and, when it takes image input, the
//! image itself; the transcript and the feed's `user_message.text` never carry the path lines,
//! and `user_message.attachments` lists the files.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use amp_core::{
    agent::memory_session,
    chat_event::{ChatEvent, PromptOrigin},
    events::{ChannelEmitter, FanOutEmitter},
    manager_feed::ManagerFeed,
    remote::{AttachedStart, envelope::AttachmentInfo, uploads::PromptAttachment},
};
use amp_tui::{Shell, ShellInfo};
use base64::Engine as _;
use rpi_ai::{
    ThinkingLevel,
    providers::faux::{FauxProvider, FauxScript, FauxStep, faux_assistant_message},
    types::{InputModality, StopReason},
};
use rpi_harness::{agent_harness::AgentHarness, types::AgentHarnessOptions};

const WAIT: Duration = Duration::from_secs(20);

/// A real 1x1 PNG (rpi decodes every image before it reaches the provider).
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn png() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(PNG_B64)
        .unwrap()
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "amp-attach-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn attachment(dir: &TempDir, id: &str, name: &str, bytes: &[u8]) -> PromptAttachment {
    let path = dir.0.join(format!("{id}-{name}"));
    std::fs::write(&path, bytes).unwrap();
    let image_mime = amp_core::remote::uploads::sniff_image(bytes);
    PromptAttachment {
        info: AttachmentInfo {
            upload_id: id.into(),
            name: name.into(),
            mime: image_mime.unwrap_or("application/pdf").into(),
            size: bytes.len() as u64,
            image: image_mime.is_some(),
        },
        path,
        image_mime,
    }
}

fn remote() -> PromptOrigin {
    PromptOrigin::Remote {
        device_id: "dev1".into(),
        device_name: "Safari on iPhone".into(),
    }
}

struct Run {
    started: AttachedStart,
    /// The provider context of the one model call, `{:?}`-printed.
    model_saw: String,
    user_messages: Vec<ChatEvent>,
    screen: String,
}

/// Sends `text` with `attachments` through the shell's remote host on a faux model that takes
/// images when `images`, and runs the turn to its end.
async fn run(images: bool, text: &str, attachments: Vec<PromptAttachment>) -> Run {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let script = FauxScript::new();
    let record = Arc::clone(&seen);
    script.set_responses(vec![FauxStep::factory(move |ctx| {
        record.lock().unwrap().push(format!("{ctx:?}"));
        faux_assistant_message("Got it.", StopReason::Stop)
    })]);
    let provider = FauxProvider::new(script);
    let mut model = provider.default_model().clone();
    if !images {
        model.input = vec![InputModality::Text];
    }
    let (tui, mut events) = ChannelEmitter::new();
    let fanout = FanOutEmitter::new();
    fanout.add_sink(tui.into_emitter());
    let feed = ManagerFeed::new();
    fanout.add_sink(feed.emitter());
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: model.clone(),
        session: memory_session(),
        models: vec![provider],
        agent_emitter: Some(fanout.clone().into_emitter()),
        ..Default::default()
    })
    .await
    .expect("harness");
    let info = ShellInfo {
        role: "amp-manager".into(),
        provider: model.provider.to_string(),
        model_id: model.id.clone(),
        thinking: ThinkingLevel::Off,
        requested_thinking: None,
        context_window: 200_000,
        cwd: "/work/amp".into(),
        git_branch: None,
        session_file: None,
        banner: vec!["AMP harness · manager".into()],
    };
    let (mut shell, mut done) = Shell::new(Arc::new(harness), info, vec![]);
    shell.set_feed(Some(Arc::clone(&feed)));
    let host = shell.remote_host();
    let start = tokio::spawn(host.start_prompt_with_attachments(
        "rp_1".into(),
        text.into(),
        remote(),
        attachments,
    ));
    // The terminal loop's tick applies the call.
    let deadline = tokio::time::Instant::now() + WAIT;
    while !start.is_finished() {
        shell.poll();
        assert!(tokio::time::Instant::now() < deadline, "no reply");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = start.await.unwrap();
    shell
        .drive_until_idle(&mut events, &mut done, WAIT)
        .await
        .expect("idle");
    feed.flush();
    let user_messages = feed
        .since(0)
        .expect("held")
        .into_iter()
        .map(|e| e.event)
        .filter(|e| e.type_tag() == "user_message")
        .collect();
    let model_saw = seen.lock().unwrap().join("\n");
    Run {
        started,
        model_saw,
        user_messages,
        screen: shell.view().render_plain(120, 40).join("\n"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_reaches_an_image_model_as_an_image_and_the_transcript_has_no_path_lines() {
    let dir = temp_dir("img");
    let shot = attachment(&dir, "u1", "shot.png", &png());
    let path = shot.path.display().to_string();
    let info = shot.info.clone();
    let r = run(true, "what is this?", vec![shot]).await;

    assert_eq!(
        r.started,
        AttachedStart {
            started: true,
            images_not_shown: vec![]
        }
    );
    // The model: the tagged text, the path line, and the image itself.
    assert!(r.model_saw.contains(PNG_B64), "{}", r.model_saw);
    assert!(!r.model_saw.contains("Image omitted"), "{}", r.model_saw);
    assert!(
        r.model_saw.contains("mime_type: \"image/png\""),
        "the image's type: {}",
        r.model_saw
    );
    assert!(
        r.model_saw.contains(&format!(
            "[remote: Safari on iPhone] what is this?\\n\\n[attached: shot.png (image/png, {} bytes) at {path}]",
            png().len()
        )),
        "{}",
        r.model_saw
    );
    // The feed: plain text, the attachment listed.
    match &r.user_messages[..] {
        [
            ChatEvent::UserMessage {
                prompt_id,
                text,
                attachments,
                ..
            },
        ] => {
            assert_eq!(prompt_id, "rp_1");
            assert_eq!(text, "what is this?");
            assert_eq!(attachments.as_deref(), Some(&[info][..]));
        }
        other => panic!("{other:?}"),
    }
    let v = serde_json::to_value(&r.user_messages[0]).unwrap();
    assert_eq!(v["attachments"][0]["upload_id"], "u1");
    assert_eq!(v["attachments"][0]["image"], true);
    // The laptop's transcript: the name, never the path.
    assert!(r.screen.contains("what is this?"), "{}", r.screen);
    assert!(r.screen.contains("[attached: shot.png]"), "{}", r.screen);
    assert!(!r.screen.contains(&path), "{}", r.screen);
    assert!(!r.screen.contains("bytes) at"), "{}", r.screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_only_model_gets_the_path_line_and_the_image_is_reported_not_shown() {
    let dir = temp_dir("txt");
    let shot = attachment(&dir, "u1", "shot.png", &png());
    let doc = attachment(&dir, "u2", "spec.pdf", b"%PDF-1.7 not an image");
    let doc_path = doc.path.display().to_string();
    // Files only: an empty text still starts the turn.
    let r = run(false, "", vec![shot, doc]).await;

    assert_eq!(
        r.started,
        AttachedStart {
            started: true,
            images_not_shown: vec!["shot.png".into()]
        },
        "the PDF is never an image, so it isn't listed"
    );
    assert!(!r.model_saw.contains(PNG_B64), "{}", r.model_saw);
    assert!(!r.model_saw.contains("ImageContent"), "{}", r.model_saw);
    assert!(r.model_saw.contains("[attached: shot.png (image/png"));
    assert!(
        r.model_saw.contains(&format!(
            "[attached: spec.pdf (application/pdf, 21 bytes) at {doc_path}]"
        )),
        "{}",
        r.model_saw
    );
    match &r.user_messages[..] {
        [
            ChatEvent::UserMessage {
                text, attachments, ..
            },
        ] => {
            assert_eq!(text, "");
            let names: Vec<&str> = attachments
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|a| a.name.as_str())
                .collect();
            assert_eq!(names, ["shot.png", "spec.pdf"]);
        }
        other => panic!("{other:?}"),
    }
    assert!(!r.screen.contains(&doc_path), "{}", r.screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_that_wont_decode_or_is_gone_is_not_shown() {
    let dir = temp_dir("bad");
    let broken = attachment(&dir, "u1", "broken.png", b"\x89PNG\r\n\x1a\nnot-really");
    let gone = attachment(&dir, "u2", "gone.png", &png());
    std::fs::remove_file(&gone.path).unwrap();
    let ok = attachment(&dir, "u3", "ok.png", &png());
    let model = FauxProvider::new(FauxScript::new()).default_model().clone();
    assert!(model.input.contains(&InputModality::Image));
    let (images, not_shown) =
        amp_tui::remote::model_images(Some(&model), &[broken, gone, ok]).await;
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].data, PNG_B64);
    assert_eq!(images[0].mime_type, "image/png");
    assert_eq!(not_shown, ["broken.png", "gone.png"]);
}
