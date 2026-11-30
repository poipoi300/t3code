//! One persistent warning for the unacknowledged requests across all environments.
use std::{cell::Cell, rc::Rc};

use futures::{StreamExt, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::view_logic::shell::request_latency::SlowRequest;
use t3_i18n::{DateFormat, TimeZone};

use crate::{
    i18n::{Value, formats, tr},
    runtime::tasks::watch,
    theme::tw,
    ui::toast::{ThreadToastData, ToastOptions, Variant, toast_manager},
};

pub(crate) fn mount(mut changes: LocalBoxStream<'static, Vec<SlowRequest>>) {
    let current = Rc::new(Cell::new(None));
    let cleanup_id = current.clone();
    cleanup(move || {
        if let Some(id) = cleanup_id.take() {
            toast_manager().close(id);
        }
    });

    watch(async move {
        let manager = toast_manager();
        while let Some(requests) = changes.next().await {
            if requests.is_empty() {
                if let Some(id) = current.take() {
                    manager.close(id);
                }
                continue;
            }
            let options = warning(requests);
            if let Some(id) = current.get() {
                // Keep the dismissed warning closed until this whole group of requests settles.
                manager.update(id, options);
            } else {
                current.set(Some(manager.add(options)));
            }
        }
    });
}

fn warning(requests: Vec<SlowRequest>) -> ToastOptions {
    let threshold_ms = requests
        .iter()
        .map(|request| request.threshold_ms)
        .min()
        .unwrap_or_default();
    let seconds = threshold_ms / 1_000 + u64::from(threshold_ms % 1_000 >= 500);
    let description = tr(
        "{count, plural, one {# request} other {# requests}} waiting longer than {seconds}s.",
        &[
            ("count", Value::Int(requests.len() as i64)),
            ("seconds", Value::Int(seconds as i64)),
        ],
    );
    ToastOptions {
        variant: Variant::Warning,
        title: "Some requests are slow".into(),
        description: Some(description.into()),
        timeout: None,
        data: ThreadToastData {
            expandable_content: Some(Rc::new(move || details(&requests))),
            expand_label: Some("Show requests".into()),
            collapse_label: Some("Hide requests".into()),
            expandable_description_trigger: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn details(requests: &[SlowRequest]) -> AnyElement {
    let zone = TimeZone::Iana(locale_settings().time_zone.to_string());
    let format = formats();
    requests.iter().fold(
        view().app_class(tw("gap-2.5 text-xs text-muted-foreground")),
        |list, request| {
            let clock = format.date(DateFormat::TimeHms, request.started_at_ms as i64, &zone, None);
            list.child(
                view()
                    .app_class(tw("min-w-0 gap-0.5 border-border/50 border-b pb-2 last:border-b-0 last:pb-0"))
                    .child(text(request.tag.clone()).app_class(tw("font-medium text-foreground")))
                    .child(text(tr("Started {time}", &[("time", Value::Text(clock))]))
                        .app_class(tw("text-3xs opacity-75"))),
            )
        },
    ).into_element()
}
