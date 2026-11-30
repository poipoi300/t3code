//! Open-source notices assembled from the locked dependency graph during the build.

use nsh_core::prelude::*;
use serde_json::Value;

use super::shell::{region, settings_page_container, settings_section};
use crate::{
    i18n::{Text, t},
    runtime::services::links::link_opener_here,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        collapsible::{CollapsibleHandle, collapsible_trigger},
        input::{InputSize, clear_or_leave, escape_input, text_field},
    },
};

const LICENSES: &str = include_str!(concat!(env!("OUT_DIR"), "/licenses.json"));
const PAGE_SIZE: usize = 40;

#[derive(Clone, PartialEq)]
struct Notice {
    name: String,
    version: String,
    license: String,
    notice: String,
    source: Option<String>,
    when_bundled: bool,
}

fn manifest() -> Value {
    serde_json::from_str(LICENSES).expect("the build emits a license manifest")
}

fn notices(manifest: &Value) -> Vec<Notice> {
    manifest["entries"]
        .as_array()
        .expect("the license manifest has entries")
        .iter()
        .map(|row| Notice {
            name: field_text(row, "name"),
            version: field_text(row, "version"),
            license: field_text(row, "license"),
            notice: field_text(row, "notice"),
            source: row["source"].as_str().map(str::to_owned),
            when_bundled: row["whenBundled"].as_bool().unwrap_or(false),
        })
        .collect()
}

fn field_text(row: &Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_owned()
}

pub fn screen() -> AnyElement {
    let manifest = manifest();
    let (entries, system): (Vec<_>, Vec<_>) = notices(&manifest)
        .into_iter()
        .partition(|notice| !notice.when_bundled);
    let missing = manifest["missingGraphs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let entries = stored(entries);
    let query = signal(String::new());
    let count = signal(PAGE_SIZE);
    let matching = computed(move || {
        let query = query.get().trim().to_lowercase();
        entries.with(|all| {
            all.iter()
                .enumerate()
                .filter(|(_, notice)| matches_query(notice, &query))
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        })
    });
    effect(move || {
        let _ = query.get();
        count.set(PAGE_SIZE);
    });
    let system = stored(system);
    settings_page_container(
        view()
            .app_class(tw("flex flex-col gap-5"))
            .child(settings_section(
                "open-source-licenses",
                Text::from("Open-source licenses"),
                view()
                    .app_class(tw("flex flex-col gap-2 p-3"))
                    .child(escape_input(
                        text_field(
                            query,
                            String::new(),
                            t("Search open-source licenses"),
                            InputSize::Default,
                            || {},
                        ),
                        move |input| clear_or_leave(query, input),
                    ))
                    .child((!missing.is_empty()).then(|| {
                        text(format!(
                            "Could not generate dependency notices for {missing}."
                        ))
                        .app_class(tw("text-xs text-warning"))
                    }))
                    .child(
                        text(move || {
                            let found = matching.with(Vec::len);
                            let total = entries.with(|entries| entries.len());
                            if found == total {
                                format!("{total} notices")
                            } else {
                                format!("{found} of {total} notices")
                            }
                        })
                        .app_class(tw("text-xs text-muted-foreground")),
                    )
                    .child(each(
                        move || {
                            matching.with(|indices| {
                                indices
                                    .iter()
                                    .take(count.get())
                                    .copied()
                                    .collect::<Vec<_>>()
                            })
                        },
                        |index| *index,
                        move |index, _| {
                            notice_row(entries.with(|all| all[index.get_untracked()].clone()))
                        },
                    ))
                    .child(region(
                        move || count.get() < matching.with(Vec::len),
                        move |more| {
                            more.then(|| {
                                action(
                                    t("Show more"),
                                    ButtonVariant::Outline,
                                    || false,
                                    move || count.update(|count| *count += PAGE_SIZE),
                                )
                            })
                        },
                    )),
            ))
            .child(region(
                move || {
                    let query = query.get().trim().to_lowercase();
                    system.with(|notices| {
                        notices
                            .iter()
                            .filter(|notice| matches_query(notice, &query))
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                },
                |entries| {
                    (!entries.is_empty()).then(|| {
                        settings_section(
                            "bundled-system-libraries",
                            Text::from("Linux system libraries (when bundled)"),
                            view()
                                .app_class(tw("flex flex-col gap-2 p-3"))
                                .children(entries.into_iter().map(notice_row)),
                        )
                    })
                },
            )),
    )
    .into_element()
}

fn matches_query(notice: &Notice, query: &str) -> bool {
    let fields = [&notice.name, &notice.version, &notice.license].map(|field| field.to_lowercase());
    query
        .split_whitespace()
        .all(|term| fields.iter().any(|field| field.contains(term)))
}

fn notice_row(entry: Notice) -> AnyElement {
    let open = CollapsibleHandle::new(false);
    let label = format!("{} {}", entry.name, entry.version)
        .trim_end()
        .to_owned();
    let entry = stored(entry);
    view()
        .app_class(tw("flex flex-col gap-2 border-t border-border/50 pt-2"))
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                .child(collapsible_trigger(
                    open,
                    Text::content(label.clone()),
                    text(label),
                    "rounded px-2 py-1 text-sm font-medium hover:bg-muted",
                ))
                .child(
                    text(entry.with(|entry| entry.license.clone()))
                        .app_class(tw("text-xs text-muted-foreground")),
                ),
        )
        .child(region(
            move || open.is_open(),
            move |open| {
                open.then(|| {
                    let entry = entry.get();
                    let link = entry.source.map(|source| {
                        let opener = link_opener_here();
                        action(
                            t("View project source"),
                            ButtonVariant::Outline,
                            || false,
                            move || opener.open(source.clone()),
                        )
                    });
                    view()
                        .app_class(tw("flex flex-col items-start gap-2 p-2"))
                        .child(
                            text(if entry.notice.is_empty() {
                                entry.license
                            } else {
                                entry.notice
                            })
                            .app_class(tw("text-wrap font-mono text-xs text-muted-foreground")),
                        )
                        .child(link)
                })
            },
        ))
        .into_element()
}

fn action(
    label: String,
    variant: ButtonVariant,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(label),
        variant,
        ButtonSize::Sm,
        disabled,
        on_press,
    )
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, process::Command};

    #[test]
    fn notices_include_published_attributions_without_copyright_placeholders() {
        let all = notices(&manifest());
        for entry in &all {
            assert!(
                !entry.notice.contains("<year>") && !entry.notice.contains("<copyright holders>"),
                "{} has an unfilled copyright template",
                entry.name
            );
        }
        let nsh = all
            .iter()
            .find(|row| row.name == "nsh-core")
            .expect("nsh-core");
        assert!(
            nsh.notice.contains("Apache License"),
            "NSH's inherited Apache license"
        );
        let ring = all.iter().find(|row| row.name == "ring").expect("ring");
        assert!(ring.notice.contains("fiat"), "ring's nested notice");
    }

    #[test]
    fn notices_do_not_fall_back_to_missing_attributions() {
        let all = notices(&manifest());
        let missing: Vec<_> = all
            .iter()
            .filter(|row| {
                row.notice
                    .contains("A complete published notice was unavailable")
            })
            .map(|row| row.name.as_str())
            .collect();
        assert!(missing.is_empty(), "incomplete notices: {missing:?}");
    }

    #[test]
    fn notices_cover_bundled_native_and_browser_assets() {
        let all = notices(&manifest());
        for (name, license) in [
            #[cfg(not(target_arch = "wasm32"))]
            ("Oniguruma", "BSD-2-Clause"),
            ("KaTeX mathematical fonts", "OFL-1.1"),
            #[cfg(target_arch = "wasm32")]
            ("base64-js", "MIT"),
            #[cfg(target_arch = "wasm32")]
            ("ieee754", "BSD-3-Clause"),
            #[cfg(target_arch = "wasm32")]
            ("buffer", "MIT"),
            #[cfg(target_arch = "wasm32")]
            ("path-browserify", "MIT"),
            ("INTER", "OFL-1.1"),
            ("LUCIDE", "ISC"),
        ] {
            assert!(
                all.iter()
                    .any(|row| row.name == name && row.license == license && row.source.is_some()),
                "{name}"
            );
        }
    }

    #[test]
    fn restored_mit_notices_include_attribution_permission_and_disclaimer() {
        let all = notices(&manifest());
        for name in [
            "qrcodegen",
            "rust-i18n-support",
            "taffy",
            "wuff",
            #[cfg(target_arch = "wasm32")]
            "rsqlite-vfs",
            #[cfg(target_os = "linux")]
            "tonic-prost",
            #[cfg(target_os = "linux")]
            "fff-grep",
            #[cfg(target_os = "linux")]
            "fff-query-parser",
            #[cfg(target_os = "linux")]
            "fff-search",
            #[cfg(target_os = "linux")]
            "heed",
            #[cfg(target_os = "linux")]
            "heed-traits",
            #[cfg(target_os = "linux")]
            "heed-types",
            #[cfg(target_os = "linux")]
            "uuid-simd",
            #[cfg(target_os = "linux")]
            "vsimd",
            #[cfg(target_os = "linux")]
            "javascriptcore6",
            #[cfg(target_os = "linux")]
            "javascriptcore6-sys",
            #[cfg(target_os = "linux")]
            "webkit6",
            #[cfg(target_os = "linux")]
            "webkit6-sys",
        ] {
            let entry = all
                .iter()
                .find(|row| row.name == name)
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!(entry.license, "MIT", "{name}");
            let notice = entry.notice.to_ascii_lowercase();
            assert!(
                notice.lines().any(|line| line.starts_with("copyright ")),
                "{name}"
            );
            assert!(notice.contains("permission is hereby granted"), "{name}");
            assert!(notice.contains("without warranty"), "{name}");
        }
        for name in [
            "mac",
            #[cfg(target_os = "linux")]
            "glidesort",
        ] {
            let entry = all
                .iter()
                .find(|row| row.name == name)
                .unwrap_or_else(|| panic!("{name}"));
            assert!(entry.notice.contains("Apache License"), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notices_cover_the_shipped_server_shell_and_linux_libraries() {
        let all = notices(&manifest());
        assert!(all.iter().any(|row| row.name == "option-ext"
            && row.license == "MPL-2.0"
            && row.source.is_some()));
        assert!(all.iter().any(|row| row.name == "nsh-platform-linux"));
        for name in ["GTK 4", "WebKitGTK 6.0"] {
            assert!(
                all.iter().any(|row| row.name == name && row.when_bundled),
                "{name}"
            );
        }
    }

    #[test]
    fn generated_notices_cover_the_normal_ui_cargo_tree_for_the_build_target() {
        let manifest = manifest();
        let missing = manifest["missingGraphs"].as_array().expect("graph status");
        assert!(
            missing.is_empty(),
            "could not generate shipped graphs: {missing:?}"
        );
        let output = Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "tree",
                "--locked",
                "--offline",
                "--edges",
                "normal,no-proc-macro",
                "--prefix",
                "none",
                "--format",
                "{p}",
                "--target",
                env!("T3_BUILD_TARGET"),
            ])
            .output()
            .expect("cargo tree");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let tree = String::from_utf8(output.stdout).expect("Cargo output");
        let third_party: BTreeSet<_> = tree
            .lines()
            .filter(|line| !line.contains(env!("CARGO_MANIFEST_DIR")))
            .filter(|line| !line.contains("/rust/crates/"))
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                Some((
                    words.next()?.to_owned(),
                    words.next()?.strip_prefix('v')?.to_owned(),
                ))
            })
            .collect();
        let generated: BTreeSet<_> = notices(&manifest)
            .into_iter()
            .filter(|entry| !entry.version.is_empty())
            .map(|entry| (entry.name, entry.version))
            .collect();
        assert!(!generated.is_empty());
        assert!(
            third_party.is_subset(&generated),
            "Missing: {:?}",
            third_party.difference(&generated).collect::<Vec<_>>()
        );
    }
}
