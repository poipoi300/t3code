//! ComposerContextRecords and the lossless, synchronous part of useComposerContextImport.
use super::{
    answer_context,
    paste_context::PASTED_ANNOTATION_MARKS_MAX,
    web_context::{self, Kind, Placement},
};
use crate::{
    ClientError,
    platform::Platform,
    types::ThreadKey,
    view_logic::context_references::{collect_references, kind_scoped_id},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use t3_contracts::composer_context::ComposerContextRecord;

fn array<'a>(raw: &'a Value, field: &str) -> &'a [Value] {
    raw[field].as_array().map_or(&[], Vec::as_slice)
}
fn string<'a>(raw: &'a Value, field: &str) -> &'a str {
    raw[field].as_str().unwrap_or_default()
}
pub fn draft_chip_records(
    draft: &Value,
) -> Result<BTreeMap<String, ComposerContextRecord>, ClientError> {
    let mut records = answer_context::records(Some(draft), Some(draft))?;
    for raw in array(draft, "terminalContexts") {
        let mut record = raw.clone();
        record["version"] = json!(1);
        record["kind"] = json!("terminal");
        record["contextId"] = json!(kind_scoped_id("terminal", string(raw, "id")));
        record["label"] = json!(answer_context::label(
            &Kind::Terminal.label(raw),
            "terminal"
        ));
        record["text"] = json!(answer_context::truncate(
            string(raw, "text").replace("\r\n", "\n").trim_matches('\n'),
            t3_contracts::composer_context::COMPOSER_CONTEXT_TERMINAL_TEXT_MAX_CHARS,
            "\n… truncated …"
        ));
        records.push(serde_json::from_value(record)?);
    }
    for raw in array(draft, "environmentContexts")
        .iter()
        .chain(draft.get("replyTo").filter(|raw| !raw.is_null()))
    {
        records.push(serde_json::from_value(raw.clone())?);
    }
    let images = array(draft, "images");
    records
        .into_iter()
        .map(|record| {
            let mut raw = serde_json::to_value(record)?;
            if raw["kind"] == "preview-annotation"
                && images
                    .iter()
                    .any(|image| image["id"] == raw["annotationId"])
            {
                raw["screenshotContextId"] =
                    json!(kind_scoped_id("image", string(&raw, "annotationId")));
            }
            Ok((
                string(&raw, "contextId").to_owned(),
                serde_json::from_value(raw)?,
            ))
        })
        .collect()
}
pub fn outgoing_message_context(
    captured_draft: &Value,
    attachments: &[crate::thread_views::outbox::DraftAttachment],
) -> Result<Option<t3_contracts::composer_context::OrchestrationMessageContext>, ClientError> {
    let lookup = draft_chip_records(captured_draft)?;
    let mut records = Vec::new();
    for (field, kind) in [
        ("terminalContexts", Some("terminal")),
        ("reviewComments", Some("review-comment")),
        ("threadContexts", None),
        ("environmentContexts", None),
    ] {
        for raw in array(captured_draft, field) {
            let id = kind.map_or_else(
                || string(raw, "contextId").to_owned(),
                |kind| kind_scoped_id(kind, string(raw, "id")),
            );
            if let Some(record) = lookup.get(&id) {
                if matches!(record, ComposerContextRecord::Terminal(record) if record.text.is_empty())
                {
                    continue;
                }
                records.push(serde_json::to_value(record)?);
            }
        }
    }
    if let Some(record) = lookup.get(string(&captured_draft["replyTo"], "contextId")) {
        records.push(serde_json::to_value(record)?);
    }
    for annotation in array(captured_draft, "previewAnnotations") {
        let id = kind_scoped_id("preview-annotation", string(annotation, "id"));
        if let Some(record) = lookup.get(&id) {
            let mut record = serde_json::to_value(record)?;
            if attachments.iter().any(|attachment| {
                !attachment.is_file() && attachment.id() == string(annotation, "id")
            }) {
                record["screenshotContextId"] =
                    json!(kind_scoped_id("image", string(annotation, "id")));
            } else {
                record
                    .as_object_mut()
                    .expect("serialized context record")
                    .remove("screenshotContextId");
            }
            records.push(record);
        }
    }
    for attachment in attachments {
        let raw = attachment.value();
        let kind = string(raw, "type");
        // Delivery binds local ids after verifying or replacing their uploaded assets.
        records.push(json!({
            "version":1,
            "kind":kind,
            "contextId":kind_scoped_id(kind, attachment.id()),
            "label":answer_context::label(attachment.name(), kind),
            "attachmentId":attachment.id(),
            "name":attachment.name(),
            "mimeType":raw["mimeType"],
            "sizeBytes":raw["sizeBytes"],
        }));
    }
    if records.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_value(
        json!({"version":1,"records":records}),
    )?))
}

/// What makes two records the same one: everything but the names a paste may replace. A pasted
/// annotation's screenshot is not imported, so it does not count either.
fn payload(mut raw: Value) -> Value {
    let preview = raw["kind"] == "preview-annotation";
    if let Some(raw) = raw.as_object_mut() {
        raw.remove("contextId");
        raw.remove("label");
        if preview {
            raw.remove("screenshotContextId");
        }
    }
    raw
}
fn producer(kind: &str, id: &str) -> String {
    id.strip_prefix(&format!("{kind}_")).unwrap_or(id).into()
}
/// The context ids the draft's attachments take.
fn attachment_ids(draft: &Value) -> impl Iterator<Item = String> + '_ {
    [
        ("images", "image"),
        ("persistedAttachments", "image"),
        ("files", "file"),
    ]
    .into_iter()
    .flat_map(|(field, kind)| {
        array(draft, field)
            .iter()
            .map(move |attachment| kind_scoped_id(kind, string(attachment, "id")))
    })
}
/// Imports `records` into the draft and returns the context id each one the draft now holds goes
/// by, keyed by the id it came with. A record the draft already holds is not added again, and one
/// whose id is taken by something else gets a new id: nothing in the draft is replaced.
pub fn import_records(
    platform: &dyn Platform,
    document: &mut Value,
    key: &str,
    thread: Option<&ThreadKey>,
    records: &[ComposerContextRecord],
    linked: &[crate::types::EnvironmentId],
) -> Result<BTreeMap<String, String>, ClientError> {
    let draft = &document["draftsByThreadKey"][key];
    let mut held = draft_chip_records(draft)?
        .into_iter()
        .map(|(id, record)| Ok((id, payload(serde_json::to_value(record)?))))
        .collect::<Result<Vec<_>, ClientError>>()?;
    let mut taken: BTreeSet<String> = held
        .iter()
        .map(|(id, _)| id.clone())
        .chain(attachment_ids(draft))
        .collect();
    let mut rewritten = BTreeMap::new();
    let now = crate::time::iso_from_epoch_ms(platform.now_epoch_ms());
    let mut ordered = records.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|record| !matches!(record, ComposerContextRecord::PreviewAnnotation(_)));
    for record in ordered {
        let mut raw = serde_json::to_value(record)?;
        let kind = string(&raw, "kind").to_owned();
        let kind = kind.as_str();
        let old = string(&raw, "contextId").to_owned();
        // Records that carry their context id. The others are stored under a producer id, which
        // the context id is derived from.
        let named = matches!(kind, "thread" | "environment" | "response");
        if !named && !matches!(kind, "terminal" | "review-comment" | "preview-annotation") {
            continue;
        }
        let mut id = match raw["annotationId"].as_str() {
            Some(annotation) if kind == "preview-annotation" && !annotation.is_empty() => {
                annotation.to_owned()
            }
            _ => producer(kind, &old),
        };
        let mut context_id = if named {
            old.clone()
        } else {
            kind_scoped_id(kind, &id)
        };
        let incoming = payload(raw.clone());
        let same = |entry: &&(String, Value)| entry.1 == incoming;
        if let Some((existing, _)) = held
            .iter()
            .filter(|(held, _)| *held == context_id || *held == old)
            .find(same)
            .or_else(|| held.iter().find(same))
        {
            rewritten.insert(old, existing.clone());
            continue;
        }
        // An id outside its kind's namespace could later name an attachment or another record.
        let conflicts = taken.contains(&old)
            || taken.contains(&context_id)
            || (named && !old.starts_with(&format!("{kind}_")))
            || (kind == "preview-annotation" && taken.contains(&kind_scoped_id("image", &id)));
        if conflicts {
            id = crate::operations::allocate_command_id(platform, None)?.0;
            context_id = kind_scoped_id(kind, &id);
            if named {
                raw["contextId"] = json!(context_id);
            }
        }
        let placement = Placement {
            append_reference: false,
            ..Default::default()
        };
        let destination_thread = thread
            .map(|thread| thread.thread.0.as_str())
            .unwrap_or_default();
        let (target, value) = match kind {
            "terminal" => {
                if thread.is_none() {
                    continue;
                }
                let mut value = raw.clone();
                value["id"] = json!(id);
                value["threadId"] = json!(destination_thread);
                value["createdAt"] = json!(now);
                (Kind::Terminal, value)
            }
            "review-comment" => {
                let mut value = raw.clone();
                value["id"] = json!(id);
                (Kind::Review, value)
            }
            "preview-annotation" => (Kind::Preview, preview_from_record(&raw, &id, &now)),
            "thread" => {
                if let Some(thread) = thread
                    && raw["environmentId"] != thread.environment.0
                    && !linked.iter().any(|id| raw["environmentId"] == id.0)
                {
                    continue;
                }
                (Kind::Thread, raw.clone())
            }
            "environment" => (Kind::Environment, raw.clone()),
            _ => {
                if let Some(thread) = thread
                    && document["draftsByThreadKey"][key]["replyTo"].is_null()
                    && raw["citation"]["threadId"] == thread.thread.0
                    && raw["citation"]["environmentId"] == thread.environment.0
                {
                    web_context::set_reply(
                        document,
                        key,
                        Some(&serde_json::from_value(raw.clone())?),
                    );
                    taken.insert(context_id.clone());
                    held.push((context_id.clone(), incoming));
                    rewritten.insert(old, context_id);
                }
                continue;
            }
        };
        web_context::add(
            document,
            key,
            target,
            &[value],
            destination_thread,
            placement,
        );
        taken.insert(context_id.clone());
        held.push((context_id.clone(), incoming));
        rewritten.insert(old, context_id);
    }
    Ok(rewritten)
}
fn preview_from_record(raw: &Value, id: &str, now: &str) -> Value {
    let context = string(raw, "contextId");
    let rect = json!({"x":0,"y":0,"width":0,"height":0});
    let elements=array(raw,"elements").iter().enumerate().map(|(index,element)|{let mut element=element.clone();element["stack"]=json!([]);element["pickedAt"]=json!(now);json!({"id":array(raw,"elementIds").get(index).cloned().unwrap_or_else(||json!(format!("{context}-element-{}",index+1))),"rect":rect,"element":element})}).collect::<Vec<_>>();
    // A paste past this is refused earlier; a stored record is not expanded past it either.
    let marks = |field: &str| {
        0..raw[field]
            .as_u64()
            .unwrap_or(0)
            .min(PASTED_ANNOTATION_MARKS_MAX)
    };
    let regions = marks("regionCount")
        .map(|index| json!({"id":format!("{context}-region-{}",index+1),"rect":rect}))
        .collect::<Vec<_>>();
    let strokes=marks("strokeCount").map(|index|json!({"id":format!("{context}-stroke-{}",index+1),"color":"","width":0,"points":[],"bounds":rect})).collect::<Vec<_>>();
    let styles=raw.get("styleChangeDetails").filter(|details|!details.is_null()).cloned().unwrap_or_else(||json!(array(raw,"styleChanges").iter().filter_map(|change|{let (property,rest)=change.as_str()?.split_once(": ")?;let (previous,value)=rest.split_once(" → ")?;Some(json!({"targetId":array(raw,"elementIds").first().cloned().unwrap_or_else(||json!(format!("{context}-element-1"))),"selector":null,"property":property,"previousValue":if previous=="(unset)"{""}else{previous},"value":value}))}).collect::<Vec<_>>()));
    json!({"id":id,"pageUrl":raw["pageUrl"],"pageTitle":raw["pageTitle"],"comment":raw["comment"],"elements":elements,"regions":regions,"strokes":strokes,"styleChanges":styles,"screenshot":null,"createdAt":now})
}
pub fn rewrite_references(prompt: &str, rewritten: &BTreeMap<String, String>) -> String {
    let mut next = String::new();
    let mut cursor = 0;
    for reference in collect_references(prompt) {
        let start = reference.start;
        let end = reference.end;
        next.push_str(&prompt[cursor..start]);
        let source = &prompt[start..end];
        if let Some(id) = rewritten.get(reference.context_id) {
            let href = source
                .find("](t3-context://v1/")
                .expect("parsed context reference")
                + 2;
            next.push_str(&source[..href]);
            next.push_str(&format!(
                "t3-context://v1/{}/{id})",
                if reference.kind == "element" {
                    "preview-annotation"
                } else {
                    reference.kind
                }
            ));
        } else {
            next.push_str(source);
        }
        cursor = end;
    }
    next.push_str(&prompt[cursor..]);
    next
}
