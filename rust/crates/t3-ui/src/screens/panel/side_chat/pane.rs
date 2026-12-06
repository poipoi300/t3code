use super::*;
use crate::keys::bindings::{Keybindings, Phase, Scope};
use crate::screens::composer::{
    attachments::{
        ComposerAttachments, composer_active_attach_button, composer_attachment_strip,
        left_out_files_toast, left_out_text_toast,
    },
    model_picker::{model_picker_create_handle, provider_model_picker},
};
use t3_client::{
    composition::lineage::SideChatModes,
    services::settings::models::{runtime_mode_description, runtime_mode_label},
    thread_views::composer::{attachment_intake::resource_from_uri, target::ComposerTarget},
};
use t3_contracts::provider_policy::RuntimeMode;

pub(super) fn pane<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    context: SurfaceContext,
) -> AnyElement {
    let pane_focused = signal(false);
    let pane = element_ref();
    pane.on_focus_in(move || pane_focused.set(true));
    pane.on_focus_out(move || pane_focused.set(false));
    // The inner composer handles its own command first. A focused pane never
    // leaves the command to the outer chat, including while its child loads.
    if let Some(keys) = use_context::<Keybindings>() {
        keys.register(
            Scope {
                phase: Phase::Capture,
                ..Default::default()
            }
            .command("composer.mode", move |event| {
                if !pane_focused.get_untracked() {
                    return false;
                }
                event.claim();
                true
            }),
        );
    }
    let visible = context.visible;
    let active = Prop::bind(move || visible.get());
    let parent = binding(c, context.thread.clone(), active);
    let shell = rt().store.shell(context.thread.environment.clone());
    let surface = context.surface;
    let child = computed(move || {
        let parent = parent.get()?;
        let SurfaceContent::SideChat { thread_id } = surface.get()?.content else {
            return None;
        };
        shell.with(|_| ());
        let child = parent.side_chat(&c.get(), &thread_id)?;
        Some((parent, child))
    });
    view()
        .element_ref(&pane)
        .app_class(tw("flex flex-1 min-w-0 min-h-0 flex-col"))
        .child(dynamic(move || {
            if let Some((parent, child)) = child.get() {
                Some(untracked(|| {
                    side_conversation(c, parent, child, context.host, active)
                }))
            } else {
                let bound = parent.get()?;
                let tab = surface.get()?;
                let actions = Actions::new(bound, active);
                let close = move || close_pane(&c.get(), actions, context.host, &tab.id, || {});
                Some(
                    view()
                        .child(text(t("Side chat")))
                        .child(control(t("Close side chat"), Icon::X, || false, close))
                        .child(text(t("This side chat was deleted.")))
                        .into_element(),
                )
            }
        }))
        .into_element()
}

pub(super) fn close_pane<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    actions: Actions,
    host: PanelHost,
    tab: &str,
    release: impl FnOnce(),
) {
    if !actions.current(client) {
        return;
    }
    let key = actions.origin.get().key;
    let panel = host.panel(key.clone());
    if panel.with_untracked(|p| p.active().is_some_and(|current| current.id == tab)) {
        release();
        host.apply(&key, Action::CloseSurface(tab.to_owned()));
    }
}

fn side_conversation<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    parent: BoundThread,
    child: BoundThread,
    host: PanelHost,
    active: Prop<bool>,
) -> AnyElement {
    let actions = Actions::new(parent, active);
    let client = c.get();
    client.open_thread(&child.key);
    let closing = child.key.clone();
    let mut lease = 0;
    host.state
        .update(|panels| lease = panels.host(closing.clone(), actions.origin.get().key));
    cleanup(move || {
        client.close_thread(&closing);
        host.state.update(|panels| panels.unhost(&closing, lease));
    });
    let projection = rt().store.thread_state(child.key.clone(), |s| {
        s.map(|s| (s.session, s.status, s.sequence, s.generation))
    });
    let parent_shell = rt().store.shell(actions.origin.get().key.environment);
    let child = stored(child);
    let live = computed(move || {
        projection.get();
        child.with(|chat| c.with(|client| chat.projection(client).is_some()))
    });
    let title = computed(move || {
        projection.get();
        child.with(|chat| {
            c.with(|client| {
                chat.projection(client)
                    .map_or_else(|| t("Side chat"), |p| p.thread.title.0.clone())
            })
        })
    });
    let run = computed(move || {
        projection.get();
        parent_shell.with(|_| ());
        let client = c.get();
        let origin = actions.origin.get();
        if !origin.main_idle(&client) {
            return None;
        }
        child
            .with(|chat| chat.lineage(&client).merge)
            .filter(|(target, _)| target == &origin.key.thread)
    });
    let can_operate = computed(move || {
        parent_shell.with(|_| ());
        rt().environments_signal().with(|_| ());
        actions
            .origin
            .with(|o| c.with(|client| o.can_operate(client)))
    });
    let bring_hint = move || {
        if !can_operate.get() {
            t("This connection cannot change threads.")
        } else if !actions
            .origin
            .with(|o| c.with(|client| o.main_idle(client)))
        {
            t("Available when the main thread is idle.")
        } else if run.with(Option::is_none) {
            t("Available after a finished reply.")
        } else {
            t("Adds this side chat to the main thread's next message.")
        }
    };
    let close = move || {
        let key = actions.origin.get().key;
        let id = format!("side-chat:{}", child.get().key.thread.0);
        host.apply(&key, Action::CloseSurface(id));
    };
    let release = use_context::<ReleaseUnused>().map(stored);
    let confirm = signal(false);
    let drafts = c.get().composer_drafts();
    let draft_key = drafts.thread_draft_key(&child.get().key);
    let draft = signal(drafts.view_key(&draft_key).prompt.to_string());
    let writable = signal(drafts.writable());
    let mut changes = drafts.changes();
    let key = draft_key.clone();
    let service = drafts.clone();
    crate::runtime::tasks::watch(async move {
        use futures::StreamExt;
        while changes.next().await.is_some() {
            let value = service.view_key(&key);
            writable.set(value.writable);
            if draft.with_untracked(|s| s.as_str() != value.prompt.as_ref()) {
                draft.set(value.prompt.to_string());
            }
        }
    });
    let draft_key = stored(draft_key);
    let set_text = move |value: String| {
        let service = c.get().composer_drafts();
        let cursor = value.encode_utf16().count();
        service.set_prompt_key(&draft_key.get(), value.clone(), cursor)?;
        draft.set(value);
        Ok::<_, ClientError>(())
    };
    let attachments = signal(None::<ComposerAttachments>);
    let attachments_disabled = signal(true);
    let attachment_owner = Owner::current();
    effect(move || {
        attachments_disabled.set(
            !can_operate.get()
                || !writable.get()
                || actions.busy.get()
                || attachments
                    .get()
                    .is_some_and(ComposerAttachments::side_chat_sending),
        );
        if writable.get() && attachments.get_untracked().is_none() {
            let target = ComposerTarget::Thread(child.get().key);
            if let Ok(session) = c.with(|client| client.composer_attachments(&target)) {
                attachments
                    .set(Some(attachment_owner.run(|| {
                        ComposerAttachments::new(session, attachments_disabled)
                    })));
            }
        }
    });
    let model_session = c.with(|client| client.composer_models(&child.get().key));
    let mut model_changes = model_session.changes();
    let modes = signal(None);
    let update_modes =
        move || modes.set(child.with(|chat| c.with(|client| chat.side_chat_modes(client))));
    update_modes();
    crate::runtime::tasks::watch(async move {
        use futures::StreamExt;
        while model_changes.next().await.is_some() {
            update_modes();
        }
    });
    let model_session = stored(model_session);
    let mode_denial = move || {
        modes.with(|state| {
            let state = state.as_ref()?;
            state
                .options
                .iter()
                .find(|(mode, _)| *mode == state.selected)
                .and_then(|(_, denial)| denial.clone())
        })
    };
    let can_send = move || {
        !attachments_disabled.get()
            && mode_denial().is_none()
            && attachments.get().is_some_and(|state| {
                use t3_client::thread_views::composer::attachment_intake::UploadState;
                let items = state.items();
                state.block_reason().is_none()
                    && !items
                        .iter()
                        .any(|item| item.upload == UploadState::Preparing || item.needs_reattach)
                    && (!draft.with(|text| t3_contracts::wire::trim_js(text).is_empty())
                        || !items.is_empty())
            })
    };
    let send = move || {
        if !untracked(can_send) {
            return;
        }
        actions.run(
            c,
            "Could not send the side chat message.",
            move |client, origin| async move {
                let service = client.composer_drafts();
                let key = draft_key.get();
                let saved = service.view_key(&key);
                let message = origin.prepare_side_message(
                    &client,
                    actions.selected().as_ref(),
                    child.get(),
                    t3_contracts::wire::trim_js(&saved.prompt).to_owned(),
                )?;
                set_text(String::new())?;
                let revision = service.prompt_revision(&key);
                match origin
                    .send_side_submission(&client, || actions.selected(), message)
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(failure) => {
                        if !failure.message_may_have_been_sent
                            && service.prompt_revision(&key) == revision
                        {
                            let _ = service.set_prompt_key(
                                &key,
                                saved.prompt.to_string(),
                                saved.cursor,
                            );
                        }
                        Err(failure.error)
                    }
                }
            },
        );
    };
    let delete = move || {
        confirm.set(false);
        actions.run(
            c,
            "Could not delete the side chat",
            move |client, origin| async move {
                origin
                    .delete_side_chat(
                        &client,
                        actions.selected().as_ref(),
                        &child.get().key.thread,
                        false,
                    )
                    .await?;
                if actions.current(&client) {
                    close();
                }
                Ok(())
            },
        );
    };
    let bring_back = move || {
        let Some((target, run)) = run.get_untracked() else {
            return;
        };
        actions.run(
            c,
            "Could not bring back the side chat",
            move |client, origin| async move {
                origin
                    .merge(
                        &client,
                        actions.selected().as_ref(),
                        &child.get(),
                        &target,
                        &run,
                    )
                    .await?;
                if actions.current(&client) {
                    notice(
                        "Brought back",
                        Variant::Success,
                        Some(t(
                            "The main thread gets this side chat with your next message there.",
                        )),
                    );
                }
                Ok(())
            },
        );
    };
    let bring_button = control(
        t("Bring back"),
        Icon::CornerLeftUp,
        move || actions.busy.get() || !can_operate.get() || run.with(Option::is_none),
        bring_back,
    );
    let delete_button = control(
        t("Delete side chat"),
        Icon::Trash2,
        move || actions.busy.get() || !can_operate.get(),
        move || {
            if c.with(|client| client.settings().client_settings().confirm_thread_delete) {
                confirm.set(true)
            } else {
                delete()
            }
        },
    );
    let close_button = control(
        t("Close side chat"),
        Icon::X,
        || false,
        move || {
            let id = format!("side-chat:{}", child.get().key.thread.0);
            close_pane(&c.get(), actions, host, &id, || {
                if let Some(release) = release {
                    (release.get().0)(&actions.origin.get().key, &child.get().key.thread);
                }
            });
        },
    );
    let heading = view()
        .app_class(tw("flex flex-row items-center gap-1 border-b"))
        .child(
            text(move || SharedString::from(title.get())).app_class(tw("min-w-0 flex-1 truncate")),
        )
        .child(
            view()
                .tooltip(tooltip(
                    tooltip_create_handle(),
                    TooltipOptions::default(),
                    text(bring_hint),
                ))
                .child(bring_button),
        )
        .child(delete_button)
        .child(close_button);
    let confirm_delete = when(
        move || confirm.get(),
        move || {
            view()
                .child(text(move || {
                    tr(
                        "Delete side chat \"{title}\"?",
                        &[("title", Value::Text(title.get()))],
                    )
                }))
                .child(text(t("This permanently clears its conversation history.")))
                .child(control(
                    t("Cancel"),
                    Icon::X,
                    || false,
                    move || confirm.set(false),
                ))
                .child(control(t("Delete"), Icon::Trash2, || false, delete))
        },
    );
    let conversation = when(
        move || live.get(),
        move || {
            let settings = crate::screens::thread::timeline::client_settings();
            let modifier = move || {
                use t3_contracts::settings::ClientSettingsSchemaSendShortcut as Setting;
                settings.with(|s| match s.send_shortcut {
                    Setting::Enter => false,
                    Setting::ModEnter => true,
                    Setting::ModEnterMultiline => draft.with(|text| text.contains(['\r', '\n'])),
                })
            };
            let focused = signal(false);
            let composer_focused = signal(false);
            let composer = element_ref();
            composer.on_focus_in(move || composer_focused.set(true));
            composer.on_focus_out(move || composer_focused.set(false));
            let permissions_open = signal(false);
            let focus_permission = signal(None);
            if let Some(keys) = use_context::<Keybindings>() {
                keys.register(
                    Scope {
                        phase: Phase::Capture,
                        ..Default::default()
                    }
                    .command("composer.mode", move |event| {
                        if !composer_focused.get_untracked() {
                            return false;
                        }
                        event.claim();
                        if !event.key.repeat {
                            toggle_permissions(
                                permissions_open,
                                focus_permission,
                                attachments_disabled.get_untracked(),
                                modes.with_untracked(|state| {
                                    state.as_ref().map(|state| state.selected)
                                }),
                                || actions.current(&c.get()),
                            );
                        }
                        true
                    }),
                );
            }
            let shortcut = when(
                move || focused.get() && can_operate.get(),
                move || {
                    on_key_with(
                        "mod+enter",
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            ..Default::default()
                        },
                        move |_| send(),
                    );
                    view()
                },
            );
            let input = element_ref();
            let editor = text_field(
                draft,
                t("Message"),
                t("Side chat message"),
                InputSize::Default,
                send,
            )
            .on_change(move |value: &str| {
                if let Err(error) = set_text(value.to_owned()) {
                    notice(
                        "Could not save the side chat draft",
                        Variant::Error,
                        Some(error.to_string()),
                    );
                }
            })
            .element_ref(&input)
            .multiline(true)
            .paste_behavior(nsh_core::PasteBehavior::ReportWithPlainTextShortcut)
            .on_paste(move |paste: &nsh_core::PasteEvent| {
                let state = attachments.get_untracked();
                if paste.dropped.text {
                    left_out_text_toast(state);
                }
                if paste.dropped.files > 0 || paste.dropped.uris > 0 {
                    left_out_files_toast();
                }
                if (paste.plain || !state.is_some_and(|state| state.paste(paste)))
                    && !paste.text.is_empty()
                {
                    input.insert_text(paste.text.clone());
                }
            })
            .submit_behavior(move || {
                if modifier() {
                    SubmitBehavior::Newline
                } else {
                    SubmitBehavior::Submit
                }
            })
            .on_focus(move || focused.set(true))
            .on_blur(move || focused.set(false))
            .disabled(move || !can_operate.get() || !writable.get());
            let running = computed(move || {
                projection.get();
                child.with(|chat| chat.interruptible_run(&c.get()))
            });
            let stop = dynamic(move || {
                running.get().map(|run| {
                    control(
                        t("Stop generation"),
                        Icon::Square,
                        move || actions.busy.get() || !can_operate.get(),
                        move || {
                            let run = run.clone();
                            actions.run(
                                c,
                                "Could not stop the side chat",
                                move |client, origin| async move {
                                    origin
                                        .stop_side_chat(
                                            &client,
                                            actions.selected().as_ref(),
                                            &child.get().key.thread,
                                            &run,
                                        )
                                        .await
                                },
                            );
                        },
                    )
                })
            });
            let submit = control(t("Send message"), Icon::Send, move || !can_send(), send);
            let focus_owner = TaskOwner::here();
            let focus = Rc::new(move || {
                focus_owner.spawn(async move {
                    next_frame().await;
                    input.focus();
                });
            });
            let guarded = model_session.get().with_current(Rc::new(move || {
                let selected = actions.selected();
                actions
                    .origin
                    .try_with(|origin| {
                        child
                            .try_with(|chat| {
                                c.try_with(|client| {
                                    origin
                                        .check_side_chat(client, selected.as_ref(), chat)
                                        .is_ok()
                                })
                                .unwrap_or(false)
                            })
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            }));
            #[cfg(test)]
            if let Some(probe) = use_context::<ModelPickProbe>() {
                let guarded = guarded.clone();
                (probe.0)(Rc::new(move |selection| {
                    guarded.set_model_selection(selection)
                }));
            }
            let mut picker = crate::runtime::services::composer::model_picker_for_session(
                guarded,
                model_picker_create_handle(),
                true,
            );
            picker.disabled_reason = Prop::bind(move || {
                attachments_disabled
                    .get()
                    .then(|| t("This connection cannot change threads."))
            });
            let select_mode = {
                let focus = focus.clone();
                Rc::new(move |mode| {
                    let selected = actions.selected();
                    let result = actions.origin.with(|origin| {
                        c.with(|client| {
                            origin.set_side_chat_mode(client, selected.as_ref(), &child.get(), mode)
                        })
                    });
                    match result {
                        Ok(()) => focus(),
                        Err(error) if crate::ui::toast::report_interrupted_write(&error) => {}
                        Err(error) => {
                            notice(
                                "Could not set the side chat's permission mode.",
                                Variant::Error,
                                Some(error_message(&error)),
                            );
                        }
                    }
                })
            };
            let model_mode = select_mode.clone();
            picker.footer = Some(Rc::new(move || {
                permissions_menu(modes, attachments_disabled, model_mode.clone(), None)
                    .into_element()
            }));
            let permissions = permissions_menu(
                modes,
                attachments_disabled,
                select_mode,
                Some((permissions_open, focus_permission)),
            );
            let attach = composer_active_attach_button(attachments, move || focus());
            let strip = dynamic(move || {
                attachments
                    .get()
                    .map(|state| untracked(|| composer_attachment_strip(state)))
            });
            let error = dynamic(move || {
                let state = attachments.get()?;
                let message = state
                    .error()
                    .or_else(|| state.block_reason())
                    .or_else(|| mode_denial().map(Text::content))?;
                Some(
                    text(move || message.resolve())
                        .role(AccessibilityRole::Alert)
                        .app_class(tw("px-3 text-xs text-destructive")),
                )
            });
            view()
                .app_class(tw("flex flex-1 min-h-0 flex-col"))
                .child(view().app_class(tw("flex flex-1 min-h-0 flex-col")).child(
                    crate::screens::thread::timeline::thread_timeline(child.get().key, true),
                ))
                .child(shortcut)
                .child(
                    view()
                        .test_id("side-chat-composer")
                        .element_ref(&composer)
                        .app_class(tw("flex min-w-0 flex-col gap-1"))
                        .on_file_drop(move |event: &nsh_core::element::FileDropEvent| {
                            if let Some(state) = attachments.get_untracked() {
                                state.drop_resources(
                                    event
                                        .uris
                                        .iter()
                                        .filter_map(|uri| resource_from_uri(uri))
                                        .collect(),
                                );
                            }
                        })
                        .child(strip)
                        .child(editor)
                        .child(error)
                        .child(
                            view()
                                .app_class(tw("flex min-w-0 items-center gap-1"))
                                .child(attach)
                                .child(provider_model_picker(picker))
                                .child(permissions)
                                .child(view().app_class(tw("flex-1")))
                                .child(stop)
                                .child(submit),
                        ),
                )
        },
    );
    view()
        .app_class(tw("flex flex-1 min-w-0 min-h-0 flex-col"))
        .test_id("side-chat-pane")
        .child(heading)
        .child(confirm_delete)
        .child(conversation)
        .into_element()
}

fn permissions_menu(
    modes: Signal<Option<SideChatModes>>,
    disabled: Signal<bool>,
    select: Rc<dyn Fn(RuntimeMode)>,
    shortcut: Option<(Signal<bool>, Signal<Option<String>>)>,
) -> impl IntoElement {
    use crate::ui::menu::{
        ItemOptions, MenuOptions, menu_horizontal_radio_group, menu_popup_with, menu_radio_item,
        menu_with_initial_focus,
    };
    let mode = move || {
        modes.with(|modes| {
            modes
                .as_ref()
                .map_or(RuntimeMode::ApprovalRequired, |modes| modes.selected)
        })
    };
    let trigger = nsh_base::button()
        .test_id("side-chat-permissions-trigger")
        .accessibility_label(move || Some(SharedString::from(tr("Permissions: {mode}", &[("mode", Value::Text(t(runtime_mode_label(&mode()))))]))))
        .disabled(move || disabled.get() || modes.with(Option::is_none))
        .app_class(tw("flex min-w-0 items-center gap-1 rounded-md px-2 py-1 hover:bg-accent focus-visible:ring-2"))
        .child(dynamic(move || icon_with_class(mode_icon(mode()), "size-4")))
        .child(text(move || SharedString::from(t(runtime_mode_label(&mode())))));
    menu_with_initial_focus(
        trigger,
        MenuOptions {
            open: shortcut.map(|(open, _)| open),
            ..Default::default()
        },
        menu_popup_with(move || {
            let preview = signal(None::<RuntimeMode>);
            let shown = move || preview.get().unwrap_or_else(mode);
            let mut options = view().app_class(tw("flex gap-1 px-2 py-1"));
            for (value, denial) in modes.get().map_or_else(Vec::new, |modes| modes.options) {
                let label = t(runtime_mode_label(&value));
                let select = select.clone();
                let item = menu_radio_item(
                    label.clone(),
                    label,
                    ItemOptions {
                        disabled: Prop::new(denial.is_some()),
                        ..Default::default()
                    },
                    icon_with_class(mode_icon(value), "size-4"),
                    move || select(value),
                );
                let row = element_ref();
                row.on_focus_in(move || preview.set(Some(value)));
                let clear = move || {
                    if preview.get_untracked() == Some(value) {
                        preview.set(None);
                    }
                };
                row.on_focus_out(clear);
                // An item hint creates an overlay above the menu and takes its
                // Escape. The web previews the description in the menu itself.
                options = options.child(
                    view()
                        .element_ref(&row)
                        .on_mouse_enter(move |_: &MouseEvent| preview.set(Some(value)))
                        .on_mouse_leave(move |_: &MouseEvent| clear())
                        .child(item),
                );
            }
            view()
                .test_id("side-chat-permissions-popup")
                .app_class(tw("flex flex-col gap-1 p-2"))
                .child(text(t("Permissions")).app_class(tw("text-xs text-muted-foreground")))
                .child(menu_horizontal_radio_group(
                    t("Permissions"),
                    move || t(runtime_mode_label(&mode())),
                    options,
                ))
                .child(text(move || {
                    SharedString::from(t(runtime_mode_label(&shown())))
                }))
                .child(
                    text(move || {
                        let value = shown();
                        modes
                            .with(|state| {
                                state.as_ref().and_then(|state| {
                                    state
                                        .options
                                        .iter()
                                        .find(|(option, _)| *option == value)
                                        .and_then(|(_, denial)| denial.clone())
                                })
                            })
                            .unwrap_or_else(|| t(runtime_mode_description(&value)))
                    })
                    .app_class(tw("text-xs text-muted-foreground")),
                )
        }),
        shortcut.map(|(_, focus)| focus),
    )
}

fn toggle_permissions(
    open: Signal<bool>,
    initial_focus: Signal<Option<String>>,
    disabled: bool,
    mode: Option<RuntimeMode>,
    current: impl FnOnce() -> bool,
) {
    if open.get_untracked() {
        initial_focus.set(None);
        open.set(false);
    } else if !disabled && current() {
        let Some(mode) = mode else { return };
        initial_focus.set(Some(t(runtime_mode_label(&mode))));
        open.set(true);
    }
}

fn mode_icon(mode: RuntimeMode) -> Icon {
    match mode {
        RuntimeMode::ApprovalRequired => Icon::Lock,
        RuntimeMode::AutoAcceptEdits => Icon::PenLine,
        RuntimeMode::Auto => Icon::ShieldCheck,
        RuntimeMode::FullAccess => Icon::ShieldOff,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod shortcut_tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;

    #[component]
    fn ShortcutReadiness() -> impl IntoElement {
        crate::theme::install(&Default::default());
        let open = signal(false);
        let request = signal(None);
        let mode = Some(RuntimeMode::FullAccess);
        toggle_permissions(open, request, false, None, || true);
        assert!(
            !open.get_untracked(),
            "a picker without permission modes stays closed"
        );
        toggle_permissions(open, request, false, mode, || false);
        assert!(
            !open.get_untracked(),
            "a picker bound to a replaced session stays closed"
        );
        assert!(request.get_untracked().is_none());
        toggle_permissions(open, request, false, mode, || true);
        assert!(open.get_untracked());
        assert_eq!(request.get_untracked().as_deref(), Some("Full access"));
        view().test_id("checked-shortcut-readiness").h(px(1.0))
    }

    #[test]
    fn lane_38_unready_modes_and_replaced_session_prevent_opening() {
        let mut fixtures = Registry::new();
        fixtures.register::<ShortcutReadiness>();
        let mut ui_sets = crate::registries();
        ui_sets.push(fixtures);
        let mut app = Headless::start(EngineConfig {
            ui_sets,
            ..EngineConfig::new(Root::new::<ShortcutReadiness>(|| ()))
        })
        .expect("mount permission shortcut state");
        app.wait_for("id:checked-shortcut-readiness")
            .expect("all shortcut state checks ran");
    }
}
