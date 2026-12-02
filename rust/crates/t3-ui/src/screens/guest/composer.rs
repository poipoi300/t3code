//! The guest's message box (the composer in `GuestPage.tsx`): several lines, Enter sends and
//! Shift+Enter adds a line, files from the picker or a paste, and a message that is kept until the
//! server has taken it.

use std::rc::Rc;

use nsh_core::picker::{FilePickRequest, PickedStatus};
use nsh_core::prelude::*;
use t3_client::guest::files::{TOO_LARGE, TOO_MANY, UNSUPPORTED, files_problem};
use t3_client::guest::session::GuestClient;
use t3_client::guest::transport::GuestFile;
use t3_client::services::assets::format_attachment_size;
use t3_contracts::guest_share::{
    GUEST_MESSAGE_MAX_ATTACHMENT_BYTES, GUEST_MESSAGE_MAX_ATTACHMENTS, GUEST_MESSAGE_MAX_LENGTH,
};

use super::refusal_text;
use crate::i18n::{Value, t, tr};
use crate::runtime::tasks::TaskOwner;
use crate::theme::tw;
use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
use crate::ui::icon::Icon;
use crate::ui::input::{InputSize, text_field};

/// A file the guest chose, held until the message goes.
#[derive(Clone)]
struct Staged {
    key: u64,
    name: String,
    content_type: String,
    bytes: Rc<Vec<u8>>,
}

impl PartialEq for Staged {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

/// The text, the files and the error line of one message under way.
#[derive(Clone, Copy)]
struct Draft {
    text: Signal<String>,
    files: Signal<Vec<Staged>>,
    problem: Signal<Option<String>>,
    sending: Signal<bool>,
    picking: Signal<bool>,
    next_key: Stored<u64>,
}

impl Draft {
    /// Stages `added` unless the whole set could not go in one message (`addFiles`).
    fn add(self, added: Vec<(String, String, Vec<u8>)>) {
        if added.is_empty() {
            return;
        }
        let mut next = self.files.get_untracked();
        for (name, content_type, bytes) in added {
            let key = self.next_key.with(|key| {
                *key += 1;
                *key
            });
            next.push(Staged {
                key,
                name,
                content_type,
                bytes: Rc::new(bytes),
            });
        }
        let problem = files_problem(
            next.iter()
                .map(|file| (file.content_type.as_str(), file.bytes.len() as u64)),
        );
        match problem {
            Some(problem) => self.problem.set(Some(problem)),
            None => {
                self.problem.set(None);
                self.files.set(next);
            }
        }
    }
}

pub(super) fn composer(
    client: GuestClient,
    owner: TaskOwner,
    at_limit: impl Fn() -> bool + Copy + 'static,
) -> AnyElement {
    let draft = Draft {
        text: signal(String::new()),
        files: signal(Vec::new()),
        problem: signal(None),
        sending: signal(false),
        picking: signal(false),
        next_key: stored(0),
    };
    let send = {
        let client = client.clone();
        move || {
            if draft.sending.get_untracked() {
                return;
            }
            let text = draft.text.get_untracked();
            let trimmed = t3_contracts::wire::trim_js(&text).to_owned();
            let staged = draft.files.get_untracked();
            if trimmed.is_empty() && staged.is_empty() {
                return;
            }
            draft.sending.set(true);
            let sent: Vec<u64> = staged.iter().map(|file| file.key).collect();
            let files = staged
                .iter()
                .map(|file| GuestFile {
                    name: file.name.clone(),
                    content_type: file.content_type.clone(),
                    bytes: file.bytes.as_ref().clone(),
                })
                .collect();
            let client = client.clone();
            owner.spawn(async move {
                let result = client.submit_with_files(&text, files).await;
                draft.sending.set(false);
                match result {
                    Ok(()) => {
                        draft.problem.set(None);
                        // Keep what was typed or attached while the request was in flight.
                        draft.text.update(|current| {
                            if t3_contracts::wire::trim_js(current) == trimmed {
                                current.clear();
                            }
                        });
                        draft
                            .files
                            .update(|files| files.retain(|file| !sent.contains(&file.key)));
                    }
                    Err(refusal) => draft.problem.set(Some(refusal_text(&refusal))),
                }
            });
        }
    };
    let pick = move || {
        if draft.picking.get_untracked() || !crate::host::file_picker_granted() {
            return;
        }
        draft.picking.set(true);
        let answer = nsh_core::element::pick_files(
            FilePickRequest::new(true, GUEST_MESSAGE_MAX_ATTACHMENTS as u32)
                .max_size(GUEST_MESSAGE_MAX_ATTACHMENT_BYTES),
        );
        owner.spawn(async move {
            let answer = answer.await;
            draft.picking.set(false);
            let picked = match answer {
                Ok(picked) => picked,
                Err(error) => {
                    draft.problem.set(Some(error.to_string()));
                    return;
                }
            };
            let mut added = Vec::new();
            let mut problem = picked.truncated.then(|| TOO_MANY.to_owned());
            for file in picked.files {
                match file.status {
                    PickedStatus::Read => {
                        added.push((file.name, file.mime, file.data.bytes().to_vec()));
                    }
                    PickedStatus::TooLarge => {
                        problem.get_or_insert_with(|| TOO_LARGE.to_owned());
                    }
                    _ => {
                        problem.get_or_insert_with(|| UNSUPPORTED.to_owned());
                    }
                }
            }
            // One that cannot go (too many, too big, unreadable) attaches none of the batch, as
            // the browser's input refuses the whole selection: a message that quietly lacks a
            // file the guest chose would be sent and read as complete.
            match problem {
                Some(problem) => draft.problem.set(Some(problem)),
                None => draft.add(added),
            }
        });
    };
    // Pasted images attach; other files attach when no text came along. NSH inserts a paste's text
    // itself, so text pasted beside an image is inserted too.
    let paste = move |event: &nsh_core::PasteEvent| {
        // A file the platform left out (past its limits) is told, and nothing of the paste is
        // attached: the rest would be sent as if it were all of it.
        if event.dropped.files > 0 {
            draft.problem.set(Some(TOO_LARGE.to_owned()));
            return;
        }
        let has_image = event
            .files
            .iter()
            .any(|file| file.mime.starts_with("image/"));
        if event.files.is_empty() || (!has_image && !event.text.is_empty()) {
            return;
        }
        draft.add(
            event
                .files
                .iter()
                .map(|file| (file.name.clone(), file.mime.clone(), file.data.clone()))
                .collect(),
        );
    };
    let editor = text_field(
        draft.text,
        t("Message"),
        t("Message"),
        InputSize::Default,
        send.clone(),
    )
    .multiline(true)
    .max_length(GUEST_MESSAGE_MAX_LENGTH as u32)
    // Enter sends and Shift+Enter (or Alt+Enter) adds a line; composing text is left alone.
    .submit_behavior(SubmitBehavior::Submit)
    .on_paste(paste);
    let staged = dynamic(move || {
        let files = draft.files.get();
        (!files.is_empty()).then(|| {
            view()
                .app_class(tw("flex flex-wrap gap-2"))
                .role(AccessibilityRole::List)
                .label(t("Attached files"))
                .child(each(
                    move || draft.files.get(),
                    |file| file.key,
                    move |file, _| staged_file(file.get_untracked(), draft),
                ))
        })
    });
    view()
        .app_class(tw("flex flex-col gap-2 border-t p-3"))
        .child(staged)
        .child(editor)
        .child(
            view()
                .app_class(tw("flex items-center gap-3"))
                .child(when(crate::host::file_picker_granted, move || {
                    button(
                        ButtonContent::Icon {
                            icon: Icon::Paperclip,
                            label: t("Attach files"),
                        },
                        ButtonVariant::Ghost,
                        ButtonSize::IconSm,
                        move || draft.picking.get() || draft.sending.get(),
                        pick,
                    )
                }))
                .child(dynamic(move || match draft.problem.get() {
                    Some(message) => text(message)
                        .app_class(tw("min-w-0 flex-1 text-xs text-destructive"))
                        .into_element(),
                    None => text(t("The owner approves each message"))
                        .app_class(tw("min-w-0 flex-1 truncate text-xs text-muted-foreground"))
                        .into_element(),
                }))
                .child(button(
                    ButtonContent::Label(t("Send")),
                    ButtonVariant::Default,
                    ButtonSize::Sm,
                    move || {
                        draft.sending.get()
                            || (draft.text.with(|text| text.trim().is_empty())
                                && draft.files.with(Vec::is_empty))
                            || at_limit()
                    },
                    send,
                )),
        )
        .into_element()
}

fn staged_file(file: Staged, draft: Draft) -> AnyElement {
    let key = file.key;
    let label = tr("Remove {name}", &[("name", Value::Text(file.name.clone()))]);
    view()
        .app_class(tw(
            "flex h-14 min-w-0 items-center gap-2 overflow-hidden rounded-lg border ps-2 pe-1 text-sm",
        ))
        .child(text(file.name.clone()).app_class(tw("max-w-40 truncate")))
        .child(
            text(format_attachment_size(file.bytes.len() as u64))
                .app_class(tw("shrink-0 text-xs text-muted-foreground")),
        )
        .child(button(
            ButtonContent::Icon {
                icon: Icon::X,
                label,
            },
            ButtonVariant::GhostMuted,
            ButtonSize::IconXs,
            || false,
            move || {
                draft.problem.set(None);
                draft.files.update(|files| files.retain(|file| file.key != key));
            },
        ))
        .into_element()
}
