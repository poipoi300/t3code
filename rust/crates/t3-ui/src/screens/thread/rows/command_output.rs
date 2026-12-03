//! The expanded command inspector. Its output lease belongs to the expanded row.

use futures::StreamExt;
use nsh_core::{element::ScrollEvent, prelude::*};
use t3_client::composition::CommandOutputLease;
use t3_client::services::command_output::{
    CommandOutputCell, TerminalSpan, command_output_plain_text, command_output_spans,
    visible_command_input, visible_command_text,
};
use t3_client::types::{EnvironmentId, ThreadKey};
use t3_client::work_log::{turn_item_detail_revision, turn_item_output_text};
use t3_contracts::base_schemas::TurnItemId;
use t3_contracts::orchestration_v2::{
    CommandOutputFrameKind, OrchestrationV2CommandOutputFrame, OrchestrationV2GetTurnItemInput,
    OrchestrationV2TurnItem,
};
use t3_contracts::orchestration_v2_id_table::IdOrIndex;

use super::work::WorkEntryRow;
use crate::i18n::{Value, t, tr};
use crate::runtime::{Rt, Shared, tasks::watch};
use crate::theme::tw;
use crate::ui::{
    button::{ButtonContent, ButtonSize, ButtonVariant, button},
    icon::Icon,
};

#[derive(Clone, Debug, PartialEq)]
struct Target {
    thread: ThreadKey,
    item: TurnItemId,
}

#[derive(Clone, Debug, PartialEq)]
enum OutputSource {
    Stream(Target),
    Detail(Target, String),
    Projected,
}

pub(super) fn command_inspector(
    row: Memo<Option<WorkEntryRow>>,
    environment: Option<EnvironmentId>,
) -> impl IntoElement {
    let runtime = use_context::<Rt>();
    let projected = computed(move || {
        row.with(|row| {
            let item = row.as_ref()?.entry.projected_item.as_ref()?;
            matches!(item.item, OrchestrationV2TurnItem::CommandExecution(_))
                .then(|| Shared(item.clone()))
        })
    });
    let source = computed(move || {
        let item = projected.get()?;
        let OrchestrationV2TurnItem::CommandExecution(command) = &item.item else {
            return None;
        };
        let (Some(environment), IdOrIndex::Id(thread), IdOrIndex::Id(id)) = (
            environment.as_ref(),
            &item.source_thread_id,
            &item.source_item_id,
        ) else {
            return Some(OutputSource::Projected);
        };
        let target = Target {
            thread: ThreadKey {
                environment: environment.clone(),
                thread: thread.clone(),
            },
            item: id.clone(),
        };
        if let Some(runtime) = runtime {
            runtime.store.track_environments();
            if runtime.backend().command_output_streaming(environment) {
                return Some(OutputSource::Stream(target));
            }
            if command.output_omitted == Some(Some(true)) {
                return Some(OutputSource::Detail(
                    target,
                    turn_item_detail_revision(&item.item),
                ));
            }
        }
        Some(OutputSource::Projected)
    });

    view()
        .app_class(tw("min-w-0 gap-1.5"))
        .child(dynamic(move || {
            let item = projected.get()?;
            let OrchestrationV2TurnItem::CommandExecution(command) = &item.item else {
                return None;
            };
            // The clipboard gets what the header shows, with CRLF pairs as written.
            let copy = visible_command_input(&command.input);
            let code = copy.replace("\r\n", "\n");
            (!code.is_empty()).then(|| {
                view()
                    .app_class(tw("flex-row items-start gap-2"))
                    .child(text(code).select_text().app_class(tw(
                        "min-w-0 flex-1 font-mono text-xs leading-relaxed text-foreground",
                    )))
                    .child(copy_button("Copy command", move || Some(copy.clone())))
            })
        }))
        .child(dynamic(move || {
            let source = source.get()?;
            Some(untracked(|| match source {
                OutputSource::Stream(target) => {
                    let lease = runtime
                        .and_then(|rt| rt.backend().command_output(&target.thread, &target.item));
                    view()
                        .child(lease.map(command_output_panel))
                        .child(exit_status(move || {
                            let item = projected.get()?;
                            exit_code(&item.item)
                        }))
                        .into_element()
                }
                fallback => {
                    let detail = match (fallback, runtime) {
                        (OutputSource::Detail(target, revision), Some(runtime)) => {
                            runtime.backend().command_item_detail(
                                &target.thread.environment,
                                OrchestrationV2GetTurnItemInput {
                                    thread_id: target.thread.thread,
                                    item_id: target.item,
                                    revision: Some(Some(revision)),
                                },
                            )
                        }
                        _ => None,
                    };
                    let detail_state = signal(None);
                    if let Some(lease) = detail {
                        let mut updates = lease.resource().observe(0);
                        detail_state.set(Some(lease.resource().snapshot()));
                        watch(async move {
                            while updates.next().await.is_some() {
                                detail_state.set(Some(lease.resource().snapshot()));
                            }
                        });
                    }
                    dynamic(move || {
                        let item = projected.get()?;
                        let state = detail_state.get();
                        let fetched = state
                            .as_ref()
                            .and_then(|state| state.value.as_ref())
                            .and_then(|result| result.item.as_ref())
                            .filter(|item| {
                                matches!(item, OrchestrationV2TurnItem::CommandExecution(_))
                            });
                        let selected = fetched.unwrap_or(&item.item);
                        let display = if let Some(output) = turn_item_output_text(selected) {
                            let cell = CommandOutputCell::default();
                            cell.apply(&OrchestrationV2CommandOutputFrame {
                                kind: CommandOutputFrameKind::Replace,
                                text: output,
                                truncated: false,
                                running: false,
                            });
                            Output::read(&cell)
                        } else if let Some(state) = &state {
                            match (&state.error, &state.value) {
                                (Some(error), _) => Output::Error(error.to_string()),
                                (_, None) => Output::Loading,
                                (_, Some(result)) if result.item.is_none() => {
                                    Output::Error(t("Output is no longer available."))
                                }
                                _ => Output::Empty,
                            }
                        } else {
                            Output::Running
                        };
                        let code = exit_code(selected);
                        Some(untracked(|| {
                            view()
                                .child(output_view(signal(display)))
                                .child(exit_status(move || code))
                        }))
                    })
                    .into_element()
                }
            }))
        }))
}

fn exit_code(item: &OrchestrationV2TurnItem) -> Option<i64> {
    match item {
        OrchestrationV2TurnItem::CommandExecution(command) => command.exit_code.flatten(),
        _ => None,
    }
}

fn exit_status(code: impl Fn() -> Option<i64> + 'static) -> impl IntoElement {
    dynamic(move || {
        code().filter(|code| *code != 0).map(|code| {
            text(tr(
                "exit {code}",
                &[("code", Value::Text(code.to_string()))],
            ))
            .app_class(tw("font-mono text-xs text-destructive"))
        })
    })
}

#[derive(Clone, PartialEq)]
enum Output {
    Loading,
    Running,
    Empty,
    Error(String),
    Text { text: SharedString, truncated: bool },
}

impl Output {
    fn read(cell: &CommandOutputCell) -> Self {
        Self::new(
            cell.text(),
            cell.error(),
            cell.read(None)
                .map(|delta| (delta.running, delta.truncated)),
        )
    }

    fn new(text: Option<String>, error: Option<String>, state: Option<(bool, bool)>) -> Self {
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            return Self::Text {
                text: text.into(),
                truncated: state.is_some_and(|(_, truncated)| truncated),
            };
        }
        if let Some(error) = error {
            return Self::Error(error);
        }
        match state {
            None => Self::Loading,
            Some((true, _)) => Self::Running,
            Some((false, _)) => Self::Empty,
        }
    }
}

pub(in crate::screens::thread) fn command_output_panel(
    lease: CommandOutputLease,
) -> impl IntoElement {
    let mut changes = lease.changes();
    let read = move || {
        let state = lease
            .read(None)
            .map(|delta| (delta.running, delta.truncated));
        Output::new(lease.text(), lease.error(), state)
    };
    let output = signal(read());
    watch(async move {
        while changes.next().await.is_some() {
            output.set(read());
        }
    });
    output_view(output)
}

fn output_view(output: Signal<Output>) -> impl IntoElement {
    let viewport = element_ref();
    let following = signal(true);
    let has_text = computed(move || output.with(|output| matches!(output, Output::Text { .. })));
    view()
        .child(dynamic(move || {
            let (message, class) = output.with(|output| match output {
                Output::Loading => (Some(t("Loading output…")), "italic text-muted-foreground"),
                Output::Empty => (Some(t("No output.")), "italic text-muted-foreground"),
                Output::Error(error) => (
                    Some(tr("Couldn't load output: {error}", &[("error", Value::Text(visible_command_text(error)))])),
                    "text-destructive",
                ),
                _ => (None, ""),
            });
            message.map(|message| text(message).app_class(tw(class)).text_size(px(12.0)))
        }))
        .child(when(move || has_text.get(), move || {
            view()
                .app_class(tw("min-w-0 gap-1"))
                .child(view().app_class(tw("items-end")).child(copy_button("Copy output", move || {
                    output.with(|output| match output {
                        Output::Text { text, .. } => Some(command_output_plain_text(text)),
                        _ => None,
                    })
                })))
                .child(scroll()
                    .element_ref(&viewport)
                    .test_id("command-output")
                    .max_h(px(320.0))
                    .on_scroll(move |event: &ScrollEvent| {
                        let remaining = event.content_size.height.0 - event.offset.y.0 - event.size.height.0;
                        following.set(remaining <= 8.0);
                    })
                    .child(view().on_layout(move |_: &Bounds<Points>| {
                        if following.get_untracked() {
                            after_answer(move || {
                                if following.get_untracked() {
                                    viewport.scroll_to_end(false);
                                }
                            });
                        }
                    }).child(dynamic(move || {
                        let Output::Text { text: source, truncated } = output.get() else {
                            return None;
                        };
                        let spans = command_output_spans(&source, dark());
                        Some(view()
                            .child(truncated.then(|| text(t("Earlier output not shown"))
                                .app_class(tw("text-xs italic text-muted-foreground"))))
                            .child(text(SharedString::default()).children(spans.into_iter().map(styled_span))
                                .select_text()
                                .app_class(tw("min-w-0 font-mono text-xs leading-relaxed text-muted-foreground"))))
                    })))
                )
        }))
}

fn copy_button(label: &str, contents: impl Fn() -> Option<String> + 'static) -> impl IntoElement {
    button(
        ButtonContent::Icon {
            icon: Icon::Copy,
            label: t(label),
        },
        ButtonVariant::GhostMuted,
        ButtonSize::IconXs,
        || false,
        move || {
            if let Some(contents) = contents() {
                set_clipboard(contents);
            }
        },
    )
}

fn styled_span(span: TerminalSpan) -> impl IntoElement {
    let mut node = text(span.text);
    if let Some(style) = span.style {
        if let Some(color) = style.color.as_deref().and_then(sgr_color) {
            node = node.text_color(color.opacity(style.opacity.unwrap_or(1.0) as f32));
        } else if let Some(opacity) = style.opacity {
            node = node.text_color(
                crate::theme::palette()
                    .muted_foreground
                    .opacity(opacity as f32),
            );
        }
        if let Some(color) = style.background_color.as_deref().and_then(sgr_color) {
            node = node.bg(color);
        }
        if style.font_weight.is_some() {
            node = node.font_weight(FontWeight(600));
        }
        if style.font_style.is_some() {
            node = node.italic();
        }
        if let Some(decoration) = style.text_decoration_line {
            if decoration.contains("underline") {
                node = node.underline();
            }
            if decoration.contains("line-through") {
                node = node.line_through();
            }
        }
    }
    node
}

fn sgr_color(value: &str) -> Option<AdaptiveColor> {
    let color = if let Some(hex) = value.strip_prefix('#') {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        let mut rgb = value.strip_prefix("rgb(")?.strip_suffix(')')?.split(',');
        let mut channel = || rgb.next()?.parse::<u8>().ok().map(u32::from);
        channel()? << 16 | channel()? << 8 | channel()?
    };
    Some(AdaptiveColor::rgb(color, color))
}
