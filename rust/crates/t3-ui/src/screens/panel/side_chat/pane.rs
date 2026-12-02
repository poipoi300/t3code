use super::*;

pub(super) fn pane<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    context: SurfaceContext,
) -> AnyElement {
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
    dynamic(move || {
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
    })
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
    let send = move || {
        let message = draft.get_untracked().trim().to_owned();
        if message.is_empty() {
            return;
        }
        actions.run(
            c,
            "Could not send the side chat message.",
            move |client, origin| async move {
                // Consume the submitted text before delivery. Restore it only on a definite refusal.
                let saved = draft.get_untracked();
                set_text(String::new())?;
                let result = origin
                    .send_side_message(
                        &client,
                        actions.selected().as_ref(),
                        &child.get().key.thread,
                        &message,
                    )
                    .await;
                if matches!(&result,Err(error) if !matches!(error,ClientError::DeliveryUnknown))
                    && actions.current(&client)
                    && draft.with_untracked(String::is_empty)
                {
                    set_text(saved)?;
                }
                result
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
            .multiline(true)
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
            let submit = control(
                t("Send message"),
                Icon::Send,
                move || {
                    actions.busy.get() || !can_operate.get() || draft.with(|s| s.trim().is_empty())
                },
                send,
            );
            view()
                .app_class(tw("flex flex-1 min-h-0 flex-col"))
                .child(view().app_class(tw("flex flex-1 min-h-0 flex-col")).child(
                    crate::screens::thread::timeline::thread_timeline(child.get().key, true),
                ))
                .child(shortcut)
                .child(editor)
                .child(stop)
                .child(submit)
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
