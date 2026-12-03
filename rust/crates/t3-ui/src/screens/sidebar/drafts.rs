//! SidebarDraftBlock renders local draft sessions ahead of the thread list.

use std::{collections::BTreeSet, rc::Rc};

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    view_logic::shell::sidebar::chrome::{DraftBlock, DraftPreview, SidebarDraft},
    workspace::ProjectKey,
};

use super::{SidebarList, actions, row::RowThreadActions, selection};
use crate::{
    i18n::{Value, t, tr},
    runtime::{Shared, tasks::watch},
    state::nav::{Navigator, Route},
    theme::{Scope, tw, tw_with},
    ui::{
        avatar::{ProjectFaviconProject, project_favicon},
        icon::{Icon, icon_with_class},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

pub(super) fn rows(
    client: Rc<dyn RowThreadActions>,
    model: Memo<Shared<SidebarList>>,
    nav: Navigator,
    selection: selection::ThreadSelectionStore,
) -> impl IntoElement {
    let mut stream = client.sidebar_drafts();
    let live = signal(None);
    watch(async move {
        while let Some(drafts) = stream.next().await {
            live.set(Some(drafts));
        }
    });
    let state = stored(DraftBlock::default());
    let scope = computed(move || {
        model.with(|model| {
            (!model.scope.is_empty()).then(|| {
                model
                    .scoped_projects
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<ProjectKey>>()
            })
        })
    });
    let active = computed(move || match nav.top() {
        Route::Draft(id) => Some(id),
        _ => None,
    });
    let drafts = computed(move || {
        live.with(|live| {
            live.as_ref().map_or_else(Vec::new, |live| {
                state.with(|state| state.rows(live, active.get(), scope.get().as_ref()))
            })
        })
    });
    let client = stored(client);
    dynamic(move || {
        let drafts = drafts.get();
        if drafts.is_empty() {
            return None;
        }
        Some(untracked(|| {
            view()
                .app_class(tw(
                    "flex min-w-0 shrink-0 flex-col px-[var(--sidebar-content-inset)]",
                ))
                .children(drafts.into_iter().map(move |draft| {
                    let project = model.with_untracked(|model| {
                        model.groups.iter().find_map(|group| {
                            let project = group
                                .group
                                .members
                                .iter()
                                .find(|project| project.key() == draft.project)?;
                            Some((
                                group.group.label.clone(),
                                ProjectFaviconProject::from_shell(
                                    project.environment.clone(),
                                    &project.project,
                                ),
                            ))
                        })
                    });
                    draft_row(draft, project, active, nav, selection, client.get())
                }))
                .child(
                    view()
                        .test_id("sidebar-draft-divider")
                        .app_class(tw("mx-2.5 my-1.5 h-px bg-sidebar-border/60")),
                )
        }))
    })
}

fn draft_row(
    draft: SidebarDraft,
    project: Option<(String, ProjectFaviconProject)>,
    active: Memo<Option<String>>,
    nav: Navigator,
    selection: selection::ThreadSelectionStore,
    client: Rc<dyn RowThreadActions>,
) -> impl IntoElement {
    let id = stored(draft.id);
    let selected = move || {
        active.with(|current| {
            current
                .as_ref()
                .is_some_and(|current| id.with(|id| id == current))
        })
    };
    let preview = match draft.preview {
        DraftPreview::Prompt(preview) => preview,
        DraftPreview::Attachments(1) => t("1 attachment"),
        DraftPreview::Attachments(count) => {
            tr("{count} attachments", &[("count", Value::from(count))])
        }
    };
    let label = [
        Some(preview.clone()),
        Some(t("Unsent draft")),
        project.as_ref().map(|(name, _)| name.clone()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ");
    let discard = move || {
        let id = id.get();
        match client.discard_sidebar_draft(&id) {
            Ok(true) if nav.top() == Route::Draft(id) => nav.open(Route::Home),
            Ok(_) => {}
            Err(error) => actions::failed("Failed to discard draft", error),
        }
    };
    let discard = stored(Rc::new(discard));
    let handle = tooltip_create_handle();
    let trigger = view()
        .test_id("sidebar-draft-row")
        .role(AccessibilityRole::Button)
        .label(label)
        .focusable(true)
        .accessibility_state(move || nsh_core::AccessibilityState {
            current: selected().then_some(nsh_core::AccessibilityCurrent::Page),
            ..Default::default()
        })
        .on_press(move || {
            selection.clear_selection();
            nav.open(Route::Draft(id.get()));
        })
        .app_class(move || tw_with(Scope::Sidebar, if selected() {
            "group/sidebar-row relative w-full cursor-pointer overflow-hidden rounded-md bg-sidebar-row-active text-left text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
        } else {
            "group/sidebar-row relative w-full cursor-pointer overflow-hidden rounded-md bg-warning/4 text-left text-sidebar-foreground hover:bg-warning/8 focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
        }, &[]))
        .child(view()
            .app_class(tw("relative z-10 h-[4.875rem] px-(--sidebar-row-content-inset) py-(--sidebar-content-inset)"))
            .child(view().app_class(tw("flex h-5 min-w-0 items-center gap-1.5"))
                .child(icon_with_class(Icon::SquarePen, "size-3.5 text-warning-foreground"))
                .child(project.map(|(name, favicon)| {
                    view().app_class(tw("flex min-w-0 flex-1 items-center gap-1.5"))
                        .child(project_favicon(move || favicon.clone(), |_| None, "size-4 shrink-0", None))
                        .child(text(name).app_class(tw("min-w-0 flex-1 truncate text-xs font-medium text-secondary-label")))
                }))
                .child(view().app_class(tw("ml-auto"))
                    .tooltip(tooltip(handle, TooltipOptions::default(), text(t("Discard draft"))))
                    .child(nsh_base::button()
                    .accessibility_label(t("Discard draft"))
                    .app_class(tw("pointer-events-none ml-auto inline-flex cursor-pointer items-center rounded-md px-1 text-muted-foreground opacity-0 hover:text-foreground focus-visible:pointer-events-auto focus-visible:opacity-100 group-hover/sidebar-row:pointer-events-auto group-hover/sidebar-row:opacity-100"))
                    .on_press(move || discard.with(|discard| discard()))
                    .child(icon_with_class(Icon::X, "size-3")))))
            .child(text(preview).app_class(tw("mt-0.5 truncate text-sm font-medium text-foreground/90"))));
    use crate::ui::menu::{ItemOptions, MenuOptions, context_menu, menu_item, menu_popup_with};
    view().app_class(tw("py-0.5")).child(context_menu(
        trigger,
        MenuOptions::default(),
        || false,
        menu_popup_with(move || {
            menu_item(
                t("Discard draft"),
                ItemOptions {
                    variant: crate::ui::menu::Variant::Destructive,
                    ..Default::default()
                },
                text(t("Discard draft")),
                move || discard.with(|discard| discard()),
            )
        }),
    ))
}
