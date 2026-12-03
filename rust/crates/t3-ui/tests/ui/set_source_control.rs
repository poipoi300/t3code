//! Source control settings over a paired client and scripted forge RPCs.

use crate::support::{DESKTOP, PHONE};
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::{
    collections::BTreeMap,
    rc::Rc,
    sync::{Arc, Mutex},
};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{FakeEnvironment, shell as fixture_shell},
    },
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

const FIXTURE_TOKEN: &str = "fixture-only-credential";

#[derive(Clone, PartialEq, Props)]
struct SourceControlFixtureProps {
    read_only: bool,
    multiple: bool,
    missing_cli: bool,
    hold_save: bool,
    /// The environment reads secret references and has a 1Password provider.
    sources: bool,
    /// Lane 24: Bitbucket and GitCafe hosts, review guides, app sign-in outcomes
    /// ([`Extra::bits`]).
    extra: u16,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Extra {
    /// Discovery also reports Bitbucket (an access token is stored) and GitCafe.
    forges: bool,
    /// Review guides are on.
    guides: bool,
    /// The app sign-in wait fails with the server's sign-in detail.
    sign_in_fails: bool,
    /// The server already holds a GitHub app sign-in.
    signed_in: bool,
    /// A dedicated writer model is saved, and Codex also offers a model that can't write text.
    writer_model: bool,
    /// A dedicated review guide model is saved, with the same extra model.
    guide_model: bool,
    /// Bitbucket is discovered with only its email saved.
    email_only: bool,
}

impl Extra {
    fn bits(self) -> u16 {
        u16::from(self.forges)
            | (u16::from(self.guides) << 1)
            | (u16::from(self.sign_in_fails) << 2)
            | (u16::from(self.signed_in) << 3)
            | (u16::from(self.writer_model) << 4)
            | (u16::from(self.guide_model) << 5)
            | (u16::from(self.email_only) << 6)
    }
    fn from_bits(bits: u16) -> Self {
        Self {
            forges: bits & 1 != 0,
            guides: bits & 2 != 0,
            sign_in_fails: bits & 4 != 0,
            signed_in: bits & 8 != 0,
            writer_model: bits & 16 != 0,
            guide_model: bits & 32 != 0,
            email_only: bits & 64 != 0,
        }
    }
}

#[component]
fn SourceControlFixture(props: SourceControlFixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let extra = Extra::from_bits(props.extra);
    provide_context(Navigator::new(Route::Settings(SettingsPage::SourceControl)));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let server = FakeEnvironment::new("forge", spawner.clone());
    server.set_permissions(if props.read_only {
        &["orchestration:read"]
    } else {
        &["orchestration:read", "settings:write"]
    });
    let mut snapshot = fixture_shell(&[("thread", "Thread")]);
    snapshot["projects"][0]["repositoryIdentity"] = json!({
        "canonicalKey":"github.com/team/project",
        "locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://github.com/team/project.git"},
        "displayName":"Project","name":"project"
    });
    server.set_shell(snapshot);
    server.register("sourceControl.appAccess", CallKind::Unary);
    server.reply(
        "sourceControl.appAccess",
        Ok(json!({"status":"not-covered"})),
    );
    server.edit_config(|config| {
        // One coding agent that writes text; no dedicated writer or review guide model yet.
        config["providers"] = json!([{
            "instanceId": "codex", "driver": "codex", "displayName": "Codex",
            "supportsTextGeneration": true, "enabled": true, "installed": true,
            "version": null, "status": "ready", "auth": {"status": "unknown"},
            "checkedAt": "1970-01-01T00:00:00.000Z",
            "models": [{"slug": "gpt-fixture", "name": "GPT Fixture", "isCustom": false, "capabilities": null}],
            "slashCommands": [], "skills": [],
        }]);
        config["settings"]["textGenerationModelSelection"] =
            json!({"instanceId": "codex", "model": "gpt-fixture"});
        config["settings"]["sourceControlWriterModelSelection"] = json!(null);
        config["settings"]["reviewGuideModelSelection"] = json!(null);
        config["settings"]["sourceControlHosts"]["github"] = json!({
            "tokens": {"github.com":"••••••","code.example.test":"••••••"}
        });
        if extra.forges {
            config["settings"]["sourceControlHosts"]["bitbucket"] =
                json!({"accessToken": "••••••", "email": "me@example.test", "apiToken": ""});
        }
        if extra.email_only {
            config["settings"]["sourceControlHosts"]["bitbucket"] =
                json!({"email": "me@example.test"});
        }
        if extra.guides {
            config["settings"]["reviewGuidesEnabled"] = json!(true);
        }
        if extra.writer_model || extra.guide_model {
            config["providers"][0]["models"]
                .as_array_mut()
                .expect("models")
                .push(json!({
                    "slug": "image-fixture", "name": "Image Fixture", "isCustom": false,
                    "capabilities": null, "supportsTextGeneration": false,
                }));
        }
        if extra.writer_model {
            config["settings"]["sourceControlWriterModelSelection"] =
                json!({"instanceId": "codex", "model": "gpt-fixture"});
        }
        if extra.guide_model {
            config["settings"]["reviewGuidesEnabled"] = json!(true);
            config["settings"]["reviewGuideModelSelection"] =
                json!({"instanceId": "codex", "model": "gpt-fixture"});
        }
        if extra.signed_in {
            config["settings"]["sourceControlHosts"]["github"]["signIns"] =
                json!({"github.com": "••••••"});
        }
        if props.sources {
            config["secretReferences"] = json!(true);
            config["settings"]["secretProviders"] = json!({
                "vault": {"kind":"one_password","label":"Personal vault","config":{"account":"my.1password.com"}}
            });
        }
    });
    let mut saved = serde_json::to_value(t3_contracts::settings::ServerSettings::default())
        .expect("saved settings fixture");
    saved["sourceControlHosts"]["github"] = json!({
        "tokens": {"github.com":"••••••","code.example.test":"••••••"}
    });
    let held_save = if props.hold_save {
        Some(server.defer_reply("server.updateSettings"))
    } else {
        server.reply("server.updateSettings", Ok(saved));
        None
    };
    server.register("server.discoverSourceControl", CallKind::Unary);
    let empty = json!({"_tag":"None"});
    let discovery = json!({
        "versionControlSystems": [],
        "sourceControlProviders": [{
            "kind":"github", "label":"GitHub", "executable":"gh", "status":if props.missing_cli {"missing"} else {"available"},
            "version":empty, "installHint":"Install gh.", "detail":empty, "appSignIn":true,
            "auth":{"status":"unauthenticated","account":empty,"host":empty,"detail":empty}
        }]
    });
    let mut discovery = discovery;
    if extra.forges {
        let providers = discovery["sourceControlProviders"]
            .as_array_mut()
            .expect("providers");
        for (kind, label) in [("bitbucket", "Bitbucket"), ("gitcafe", "GitCafe")] {
            providers.push(json!({
                "kind":kind, "label":label, "status":"available",
                "version":empty, "installHint":"Use a token.", "detail":empty,
                "auth":{"status":"unauthenticated","account":empty,"host":empty,"detail":empty}
            }));
        }
    }
    for _ in 0..3 {
        server.reply("server.discoverSourceControl", Ok(discovery.clone()));
    }
    let other = FakeEnvironment::at_origin("other", "https://other.test", spawner.clone());
    other.set_permissions(&["orchestration:read", "settings:write"]);
    other.register("server.discoverSourceControl", CallKind::Unary);
    let mut other_discovery = discovery;
    other_discovery["sourceControlProviders"][0]["label"] = json!("Other GitHub");
    other.reply("server.discoverSourceControl", Ok(other_discovery));
    for method in [
        "sourceControl.signInStart",
        "sourceControl.signInWait",
        "sourceControl.signInCancel",
    ] {
        server.register(method, CallKind::Unary);
    }
    server.reply("sourceControl.signInStart", Ok(json!({
        "userCode":"ABCD-EFGH","verificationUri":"https://github.com/login/device","expiresAt":1800000000000_u64
    })));
    let pending = if extra.sign_in_fails {
        server.reply(
            "sourceControl.signInWait",
            Err(json!({
                "_tag":"SourceControlSignInError", "provider":"github", "host":"github.com",
                "reason":"expired", "detail":"The sign-in code expired. Start again.",
            })),
        );
        None
    } else {
        Some(server.defer_reply("sourceControl.signInWait"))
    };
    server.reply("sourceControl.signInCancel", Ok(json!(null)));

    let store = ClientStore::default();
    let platform = server.platform();
    let host = platform.fake.clone();
    let client = ClientRuntime::new(
        platform.with_environment(&other),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let first = server.pairing();
    let second = props.multiple.then(|| other.pairing());
    let pairing_client = client.clone();
    let ready = signal(false);
    spawner(
        async move {
            pairing_client
                .pair(first)
                .await
                .expect("pair the forge settings fixture");
            if let Some(second) = second {
                pairing_client
                    .pair(second)
                    .await
                    .expect("pair the second machine");
            }
            ready.set(true);
        }
        .boxed_local(),
    );
    let result = signal("");
    let observed = signal(String::new());
    let observer = server.clone();
    on_key("ctrl+shift+j", move |_| {
        observed.set(format!(
            "observed: {}",
            json!({
                "updates": observer.calls("server.updateSettings"),
                "opened": host.opened_urls(),
            })
        ));
    });
    let dropped = server.clone();
    on_key("ctrl+shift+d", move |_| dropped.disconnect_sockets());
    on_key("ctrl+shift+u", move |_| {
        let _keep_replies_pending = (&pending, &held_save);
        let access = server.calls("sourceControl.appAccess");
        let calls = server.calls("server.updateSettings");
        let other_calls = other.calls("server.updateSettings");
        if props.read_only {
            assert!(calls.is_empty());
            assert!(server.calls("sourceControl.signInStart").is_empty());
            result.set("No source control write sent");
        } else if props.multiple {
            let expected = |calls: &[serde_json::Value]| {
                calls.len() == 1
                    && calls[0]["patch"]["offeredSourceControlProviders"]["github"] == false
            };
            if expected(&calls) && other_calls.is_empty() {
                result.set("Offer saved on GitHub machine only");
            } else if expected(&other_calls) && calls.is_empty() {
                result.set("Offer saved on Other GitHub machine only");
            } else {
                result.set("Offer was not scoped to one machine");
            }
        } else if access.is_empty() {
            result.set("No app access request sent");
        }
        if calls.iter().any(|call| {
            call["patch"]["sourceControlWritingStyle"]["mode"] == "conventional_commits"
        }) {
            result.set("Writing mode verified");
        }
        if calls.iter().any(|call| {
            let tokens = &call["patch"]["sourceControlHosts"]["github"]["tokens"];
            tokens["github.com"] == FIXTURE_TOKEN && tokens["code.example.test"] == "••••••"
        }) {
            result.set("Token request verified");
        }
        if calls.len() == 1
            && calls[0]["patch"]["sourceControlHosts"]["github"]["tokens"]["github.com"]
                == json!({"provider":"vault","reference":"op://Private/GitHub/token"})
        {
            result.set("Reference request verified");
        }
        let cancel = server.calls("sourceControl.signInCancel");
        if cancel == [json!({"provider":"github","host":"github.com"})]
            && server.calls("sourceControl.signInWait") == cancel
            && server.calls("sourceControl.signInStart") == cancel
        {
            result.set("Sign-in cancellation verified");
        }
    });
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let page = view()
        .flex_1()
        .child(when(move || ready.get(), || text("Fixture paired")))
        .child(text(move || result.get()))
        .child(text(move || observed.get()))
        .child(untracked(|| {
            t3_ui::app::provide_client_services(&client);
            shell::screen_for(SettingsPage::SourceControl, &client)
        }));
    t3_ui::ui::toast::toast_provider(page, t3_ui::ui::toast::Position::BottomRight)
}

fn start(window: (f32, f32)) -> Headless {
    let mut app = start_fixture(window, false, false);
    expand_github(&mut app);
    app
}

fn start_fixture(window: (f32, f32), read_only: bool, multiple: bool) -> Headless {
    start_configured_fixture(
        window,
        SourceControlFixtureProps {
            read_only,
            multiple,
            missing_cli: false,
            hold_save: false,
            sources: false,
            extra: Extra::default().bits(),
        },
    )
}

fn start_configured_fixture(window: (f32, f32), props: SourceControlFixtureProps) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::new::<SourceControlFixture>(move || props.clone()))
    };
    if window == DESKTOP {
        config.environment.os = nsh_core::platform::Os::Linux;
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    }
    let mut app = Headless::start(config).expect("headless source control settings");
    app.wait_for("Fixture paired")
        .expect("all fixture environments ready");
    app
}

fn expand_github(app: &mut Headless) {
    app.wait_for("role:button[Toggle GitHub details]")
        .expect("the paired forge discovery result");
    app.press("role:button[Toggle GitHub details]")
        .expect("expand GitHub settings");
}

fn replace_token(window: (f32, f32)) {
    use nsh_core::MountItem;

    let mut app = start_fixture(window, false, false);
    let input_configs = Arc::new(Mutex::new(BTreeMap::new()));
    let observed = input_configs.clone();
    app.observe(move |_, batch| {
        for item in &batch.items {
            if let MountItem::Input { id, config } = item {
                observed
                    .lock()
                    .expect("input configs")
                    .insert(*id, config.secure);
            }
        }
    });
    expand_github(&mut app);
    app.wait_for("label:GitHub token")
        .expect("the masked replacement field");
    let id = app.screen().id("label:GitHub token").expect("token input");
    assert_eq!(
        input_configs.lock().expect("input configs").get(&id),
        Some(&true)
    );
    app.type_text("label:GitHub token", FIXTURE_TOKEN)
        .expect("enter a replacement");
    assert!(!app.screen().texts().contains(&FIXTURE_TOKEN));
    app.press("role:button[Save]")
        .expect("save the replacement");
    app.settle();
    app.press_key("ctrl+shift+u")
        .expect("check the credential write");
    app.wait_for("Token request verified")
        .expect("replacement and sibling marker reached the environment");
}

#[test]
fn the_token_field_is_cleared_at_submit_before_the_save_answers() {
    let mut app = start_configured_fixture(
        DESKTOP,
        SourceControlFixtureProps {
            read_only: false,
            multiple: false,
            missing_cli: false,
            hold_save: true,
            sources: false,
            extra: Extra::default().bits(),
        },
    );
    expand_github(&mut app);
    app.wait_for("label:GitHub token")
        .expect("the masked replacement field");
    app.type_text("label:GitHub token", FIXTURE_TOKEN)
        .expect("enter a replacement");
    let typed = app.screen();
    assert_eq!(
        typed.input_text("label:GitHub token").expect("one field"),
        Some(FIXTURE_TOKEN)
    );
    app.press("role:button[Save]")
        .expect("save the replacement");
    app.settle();
    assert_eq!(
        app.screen()
            .input_text("label:GitHub token")
            .expect("one field"),
        Some("")
    );
    app.press_key("ctrl+shift+u")
        .expect("check the credential write");
    app.wait_for("Token request verified")
        .expect("the literal was sent before the field was cleared");
}

#[test]
fn a_lost_token_save_says_it_may_not_have_applied() {
    let mut app = start_configured_fixture(
        DESKTOP,
        SourceControlFixtureProps {
            read_only: false,
            multiple: false,
            missing_cli: false,
            hold_save: true,
            sources: false,
            extra: Extra::default().bits(),
        },
    );
    expand_github(&mut app);
    app.wait_for("label:GitHub token")
        .expect("the masked replacement field");
    app.type_text("label:GitHub token", FIXTURE_TOKEN)
        .expect("enter a replacement");
    app.press("role:button[Save]")
        .expect("save the replacement");
    app.settle();
    app.press_key("ctrl+shift+d").expect("drop the connection");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("lost reply");
}

#[test]
fn replaces_the_selected_host_token_on_desktop() {
    replace_token(DESKTOP);
}

#[test]
fn replaces_the_selected_host_token_on_phone() {
    replace_token(PHONE);
}

#[test]
fn cancels_an_in_progress_forge_sign_in() {
    let mut app = start(DESKTOP);
    app.press("role:button[Sign in with GitHub]")
        .expect("start sign-in");
    app.wait_for("ABCD-EFGH").expect("the server's device code");
    app.press("role:button[Cancel]").expect("cancel sign-in");
    app.settle();
    app.press_key("ctrl+shift+u")
        .expect("check the forge requests");
    app.wait_for("Sign-in cancellation verified")
        .expect("all operations targeted the same forge");
}

#[test]
fn writes_repository_writing_mode_to_the_selected_environment() {
    let mut app = start(DESKTOP);
    app.scroll("id:settings-page-content", px(1250.0))
        .expect("reach writing settings");
    app.press("role:combobox[Commit and pull request writing]")
        .expect("open writing styles");
    app.press("role:option[Conventional Commits]")
        .expect("choose Conventional Commits");
    app.settle();
    app.press_key("ctrl+shift+u").expect("read fixture writes");
    app.wait_for("Writing mode verified")
        .expect("the selected environment received the writing mode");
}

#[test]
fn app_access_stays_on_the_pull_request_page() {
    let mut app = start(DESKTOP);
    app.press("role:button[/^Project scope:/]")
        .expect("pick a project scope");
    app.press("role:menuitemradio[Project]")
        .expect("select the repository's project");
    app.wait_for("role:button[Toggle GitHub details]")
        .expect("load the selected environment");
    app.press("role:button[Toggle GitHub details]")
        .expect("show GitHub details");
    app.settle();
    app.press_key("ctrl+shift+u")
        .expect("read the app access request");
    app.wait_for("No app access request sent")
        .expect("settings leaves the app access notice to pull request details");
}

#[test]
fn offer_updates_only_the_displayed_environment() {
    let mut app = start_fixture(DESKTOP, false, true);
    app.wait_for("role:switch[/^Offer .*GitHub when/]")
        .expect("discovered forge");
    let label = if app.screen().shows("Other GitHub") {
        "Other GitHub"
    } else {
        "GitHub"
    };
    app.press(&format!(
        "role:switch[Offer {label} when adding or publishing a project]"
    ))
    .expect("toggle offer");
    app.settle();
    app.press_key("ctrl+shift+u")
        .expect("read both environments' writes");
    app.wait_for(&format!("Offer saved on {label} machine only"))
        .expect("only the displayed machine was updated");
}

#[test]
fn read_only_forge_settings_cannot_send_writes() {
    let mut app = start_fixture(PHONE, true, false);
    expand_github(&mut app);
    for control in [
        "label:GitHub token",
        "role:button[Save]",
        "role:button[Sign in with GitHub]",
        "role:switch[/^Offer GitHub when/]",
    ] {
        assert!(
            !app.screen()
                .enabled(control)
                .expect("read-only control is mounted"),
            "{control} is enabled"
        );
        let _ = app.press(control);
    }
    let _ = app.type_text("label:GitHub token", FIXTURE_TOKEN);
    app.press_key("ctrl+shift+u").expect("check read-only RPCs");
    app.wait_for("No source control write sent")
        .expect("no writes reached the server");
}

#[test]
fn missing_cli_still_allows_tokens_but_hides_cli_accounts() {
    let mut app = start_configured_fixture(
        DESKTOP,
        SourceControlFixtureProps {
            read_only: false,
            multiple: false,
            missing_cli: true,
            hold_save: false,
            sources: false,
            extra: Extra::default().bits(),
        },
    );
    expand_github(&mut app);
    app.wait_for("label:GitHub token")
        .expect("personal tokens are still supported");
    assert!(!app.screen().shows(
        "Sign in with gh auth login on the server host, then rescan to choose accounts here."
    ));
}

fn start_with_sources() -> Headless {
    let mut app = start_configured_fixture(
        DESKTOP,
        SourceControlFixtureProps {
            read_only: false,
            multiple: false,
            missing_cli: false,
            hold_save: false,
            sources: true,
            extra: Extra::default().bits(),
        },
    );
    expand_github(&mut app);
    app.wait_for("role:combobox[GitHub token source]")
        .expect("the token's source select");
    app
}

/// SourceControlTokenSettings' SecretSourceInput: the token is saved as a reference to the
/// configured provider, never resolved here.
#[test]
fn a_token_is_saved_as_a_reference_to_a_configured_provider() {
    let mut app = start_with_sources();
    app.press("role:combobox[GitHub token source]")
        .expect("open sources");
    app.press("role:option[Personal vault]").expect("vault");
    app.wait_for("label:GitHub token reference")
        .expect("the reference field");
    app.type_text("label:GitHub token reference", "op://Private/GitHub")
        .expect("an incomplete reference");
    app.wait_for("Use a 1Password reference like op://vault/item/field.")
        .expect("the definition's message");
    assert!(
        !app.screen().enabled("role:button[Save]").expect("save"),
        "an invalid reference cannot be saved"
    );
    app.type_text("label:GitHub token reference", "/token")
        .expect("complete the reference");
    assert!(
        !app.screen()
            .shows("Use a 1Password reference like op://vault/item/field.")
    );
    app.press("role:button[Save]").expect("save");
    app.settle();
    app.press_key("ctrl+shift+u").expect("check the write");
    app.wait_for("Reference request verified")
        .expect("the reference reached the environment as a reference");
}

/// A secret typed for Value is dropped when another source is picked: switching back shows an
/// empty field, and nothing typed is sent.
#[test]
fn switching_the_token_source_drops_the_typed_secret() {
    let mut app = start_with_sources();
    app.type_text("label:GitHub token", FIXTURE_TOKEN)
        .expect("type a token");
    app.press("role:combobox[GitHub token source]")
        .expect("open sources");
    app.press("role:option[Personal vault]").expect("vault");
    app.press("role:combobox[GitHub token source]")
        .expect("open sources");
    app.press("role:option[Value]").expect("back to a value");
    assert_eq!(
        app.screen()
            .input_text("label:GitHub token")
            .expect("one field"),
        Some("")
    );
    assert!(
        !app.screen().enabled("role:button[Save]").expect("save"),
        "nothing to save"
    );
}

// ---- Lane 24: host forms, sign-in, model rows --------------------------------------------

fn start_extra(window: (f32, f32), extra: Extra, sources: bool, hold_save: bool) -> Headless {
    start_configured_fixture(
        window,
        SourceControlFixtureProps {
            read_only: false,
            multiple: false,
            missing_cli: false,
            hold_save,
            sources,
            extra: extra.bits(),
        },
    )
}

fn forges() -> Extra {
    Extra {
        forges: true,
        ..Extra::default()
    }
}

fn observed(app: &mut Headless) -> serde_json::Value {
    app.settle();
    app.press_key("ctrl+shift+j").expect("read the fixture");
    let line = app
        .screen()
        .texts()
        .into_iter()
        .find(|text| text.starts_with("observed: "))
        .map(str::to_owned)
        .expect("observed line");
    serde_json::from_str(line.trim_start_matches("observed: ")).expect("observed json")
}

fn host_patches(app: &mut Headless, host: &str) -> Vec<serde_json::Value> {
    observed(app)["updates"]
        .as_array()
        .expect("updates")
        .iter()
        .map(|call| call["patch"]["sourceControlHosts"][host].clone())
        .collect()
}

fn expand(app: &mut Headless, label: &str) {
    let toggle = format!("role:button[Toggle {label} details]");
    app.wait_for(&toggle).expect("the discovered host");
    app.press(&toggle).expect("expand the host");
}

/// SourceControlHostSettings: Bitbucket's form in the schema's order and wording; the email
/// is saved on Return and only it is sent.
#[test]
fn a_bitbucket_email_is_saved_alone_on_return() {
    let mut app = start_extra(DESKTOP, forges(), false, false);
    expand(&mut app, "Bitbucket");
    app.wait_for("label:Atlassian account email")
        .expect("the email field");
    for line in [
        "Access token",
        "Scoped to one repository, project, or workspace. Create it in that item's Bitbucket settings.",
        "With an API token instead of an access token.",
        "API token",
        "Reaches every repository your Atlassian account can. Give it read and write access to repositories and pull requests, and read:user:bitbucket.",
    ] {
        assert!(app.screen().shows(line), "{line}");
    }
    assert_eq!(
        app.screen()
            .input_text("label:Atlassian account email")
            .expect("one field"),
        Some("me@example.test")
    );
    let field = "label:Atlassian account email";
    app.clear(field).expect("clear the email");
    app.type_text(field, " you@example.com ")
        .expect("type an email");
    app.press_key("enter").expect("commit the email");
    assert_eq!(
        host_patches(&mut app, "bitbucket"),
        [json!({"email": "you@example.com"})]
    );
}

/// A secret field is masked, holds only the replacement, and is sent once even when Return is
/// pressed again while the save is pending.
#[test]
fn a_bitbucket_api_token_is_masked_and_sent_once() {
    use nsh_core::MountItem;
    let mut app = start_extra(DESKTOP, forges(), false, true);
    let secure = Arc::new(Mutex::new(BTreeMap::new()));
    let observed_inputs = secure.clone();
    app.observe(move |_, batch| {
        for item in &batch.items {
            if let MountItem::Input { id, config } = item {
                observed_inputs
                    .lock()
                    .expect("input configs")
                    .insert(*id, config.secure);
            }
        }
    });
    expand(&mut app, "Bitbucket");
    app.wait_for("label:API token")
        .expect("the API token field");
    let id = app.screen().id("label:API token").expect("token input");
    assert_eq!(secure.lock().expect("input configs").get(&id), Some(&true));
    // Stored: the access token says so and never shows a value.
    assert_eq!(
        app.screen()
            .input_text("label:Access token")
            .expect("one field"),
        Some("")
    );
    app.type_text("label:API token", FIXTURE_TOKEN)
        .expect("type a token");
    app.press_keys(&["enter", "enter"]).expect("commit twice");
    assert!(!app.screen().texts().contains(&FIXTURE_TOKEN));
    assert_eq!(
        app.screen()
            .input_text("label:API token")
            .expect("one field"),
        Some("")
    );
    assert_eq!(
        host_patches(&mut app, "bitbucket"),
        [json!({"apiToken": FIXTURE_TOKEN})]
    );
}

/// GitCafe's token through the shared SecretSourceInput: an invalid reference shows the
/// definition's message and is not sent; a valid one is sent as a reference.
#[test]
fn a_gitcafe_token_reference_is_checked_and_sent_as_a_reference() {
    let mut app = start_extra(DESKTOP, forges(), true, false);
    expand(&mut app, "GitCafe");
    app.wait_for("role:combobox[Token source]")
        .expect("the token's source select");
    assert!(app.screen().shows(
        "A git.cafe token, used before CAFE_TOKEN and the cafe login, so GitCafe works without the CLI signed in."
    ));
    app.press("role:combobox[Token source]")
        .expect("open sources");
    app.press("role:option[Personal vault]").expect("vault");
    app.type_text("label:Token reference", "op://Private/GitCafe")
        .expect("an incomplete reference");
    app.press_key("enter").expect("try to commit");
    app.wait_for("Use a 1Password reference like op://vault/item/field.")
        .expect("the definition's message");
    app.type_text("label:Token reference", "/token")
        .expect("complete the reference");
    app.press_key("enter").expect("commit the reference");
    assert_eq!(
        host_patches(&mut app, "gitcafe"),
        [json!({"token": {"provider": "vault", "reference": "op://Private/GitCafe/token"}})]
    );
}

/// "Clear {label}" clears one stored field; "Remove" clears every saved field.
#[test]
fn a_bitbucket_field_is_cleared_and_the_form_removed() {
    let mut app = start_extra(PHONE, forges(), false, false);
    expand(&mut app, "Bitbucket");
    app.wait_for("role:button[Clear Access token]")
        .expect("a stored access token can be cleared");
    assert!(
        !app.screen()
            .matches("role:button[Clear API token]")
            .expect("selector"),
        "nothing stored there"
    );
    assert!(
        app.screen()
            .matches("role:button[Clear Access token]")
            .expect("selector")
    );
    app.press("role:button[Clear Access token]").expect("clear");
    app.settle();
    app.press("role:button[Remove]").expect("remove");
    // The API token was never set, so Remove leaves it out.
    let patches = host_patches(&mut app, "bitbucket");
    assert_eq!(patches[0], json!({"accessToken": ""}));
    assert_eq!(patches.len(), 2, "{patches:?}");
    assert!(patches[1].get("apiToken").is_none(), "{patches:?}");
    assert_eq!(patches[1]["email"], json!(""), "{patches:?}");
}

/// With only the email saved, Remove clears only the email.
#[test]
fn removing_a_form_with_only_an_email_clears_only_the_email() {
    let mut app = start_extra(
        DESKTOP,
        Extra {
            forges: true,
            email_only: true,
            ..Extra::default()
        },
        false,
        false,
    );
    expand(&mut app, "Bitbucket");
    app.wait_for("role:button[Remove]")
        .expect("something is saved");
    app.press("role:button[Remove]").expect("remove");
    assert_eq!(host_patches(&mut app, "bitbucket"), [json!({"email": ""})]);
}

/// Without `settings:write`, the host form's fields and buttons are inert.
#[test]
fn a_read_only_host_form_sends_nothing() {
    let mut app = start_configured_fixture(
        DESKTOP,
        SourceControlFixtureProps {
            read_only: true,
            multiple: false,
            missing_cli: false,
            hold_save: false,
            sources: false,
            extra: forges().bits(),
        },
    );
    expand(&mut app, "Bitbucket");
    app.wait_for("label:API token").expect("the form");
    for control in [
        "label:API token",
        "label:Atlassian account email",
        "role:button[Clear Access token]",
        "role:button[Remove]",
    ] {
        assert!(
            !app.screen().enabled(control).expect("mounted"),
            "{control} is enabled"
        );
        let _ = app.press(control);
    }
    let _ = app.type_text("label:API token", FIXTURE_TOKEN);
    let _ = app.press_key("enter");
    assert_eq!(observed(&mut app)["updates"], json!([]));
}

/// SourceControlAppSignInSettings: the device code with its copy button, "Copy code & open
/// GitHub" (copies and opens the server's address), and when the code expires.
#[test]
fn the_device_code_is_copied_and_github_opened() {
    let mut app = start(DESKTOP);
    app.press("role:button[Sign in with GitHub]")
        .expect("start sign-in");
    app.wait_for("label:ABCD-EFGH").expect("the device code");
    assert!(
        app.screen()
            .shows("Approve the app on GitHub to finish signing in.")
    );
    assert!(
        app.screen().texts().iter().any(|text| text
            .starts_with("Waiting for approval · code expires at ")
            && text.len() > "Waiting for approval · code expires at ".len()),
        "the expiry time"
    );
    app.press("role:button[Copy code]").expect("copy");
    assert_eq!(app.screen().clipboard(), Some("ABCD-EFGH"));
    app.set_clipboard(None);
    app.press("role:button[Copy code & open GitHub]")
        .expect("copy and open");
    assert_eq!(app.screen().clipboard(), Some("ABCD-EFGH"));
    assert_eq!(
        observed(&mut app)["opened"],
        json!(["https://github.com/login/device"])
    );
}

/// A failed sign-in shows the server's sign-in detail and offers to try again.
#[test]
fn a_failed_sign_in_shows_the_servers_detail() {
    let mut app = start_extra(
        DESKTOP,
        Extra {
            sign_in_fails: true,
            ..Extra::default()
        },
        false,
        false,
    );
    expand_github(&mut app);
    app.press("role:button[Sign in with GitHub]")
        .expect("start sign-in");
    app.wait_for("The sign-in code expired. Start again.")
        .expect("the server's detail");
    assert!(
        app.screen()
            .enabled("role:button[Try again]")
            .expect("retry")
    );
}

/// Signed in with the app: the install and management links open GitHub's fixed pages.
#[test]
fn a_signed_in_app_links_to_its_installation_and_management() {
    let mut app = start_extra(
        DESKTOP,
        Extra {
            signed_in: true,
            ..Extra::default()
        },
        false,
        false,
    );
    expand_github(&mut app);
    app.wait_for("Reaches repositories in accounts and organizations that installed the app.")
        .expect("the signed-in footer");
    app.press("role:button[Install on an organization]")
        .expect("install");
    app.press("role:button[Manage on GitHub]").expect("manage");
    assert_eq!(
        observed(&mut app)["opened"],
        json!([
            "https://github.com/apps/t3-code-for-github/installations/new",
            "https://github.com/settings/apps/authorizations"
        ])
    );
}

fn writes_of(app: &mut Headless, key: &str) -> Vec<serde_json::Value> {
    observed(app)["updates"]
        .as_array()
        .expect("updates")
        .iter()
        .filter_map(|call| call["patch"].get(key).cloned())
        .collect()
}

/// The writer model row under Advanced: on seeds it from the text generation model; off
/// clears it.
#[test]
fn the_writer_model_switch_seeds_a_dedicated_model() {
    let mut app = start(DESKTOP);
    app.scroll("id:settings-page-content", px(1600.0))
        .expect("reach writing settings");
    if !app
        .screen()
        .matches("role:switch[Use a separate source control writer model]")
        .expect("selector")
    {
        app.press("role:button[/Advanced/]")
            .expect("show advanced settings");
    }
    app.wait_for("role:switch[Use a separate source control writer model]")
        .expect("the writer model row");
    assert!(app.screen().shows(
        "Model for commit messages, pull request text, and branch or bookmark names. When disabled, use the text generation model configured for this environment."
    ));
    app.press("role:switch[Use a separate source control writer model]")
        .expect("turn on");
    let writes = writes_of(&mut app, "sourceControlWriterModelSelection");
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(writes[0]["instanceId"].is_string(), "{writes:?}");
}

/// Review guides on: the guide model row, TS wording, and the switch's write.
#[test]
fn the_review_guide_model_switch_writes_a_coding_agent() {
    let mut app = start_extra(
        DESKTOP,
        Extra {
            guides: true,
            ..Extra::default()
        },
        false,
        false,
    );
    app.scroll("id:settings-page-content", px(1600.0))
        .expect("reach writing settings");
    app.wait_for("role:switch[Use a separate review guide model]")
        .expect("the review guide model row");
    for line in [
        "Add a Guide tab to pull requests. An agent explains the changes and points out decisions that need review.",
        "Must be a coding agent: it reads the pull request over many steps. Off uses the writer model, or Codex or Claude if that model is a text generator.",
        "Your preferences for review guides: what to show first, dwell on, or skip. The guide's format and coverage stay the same.",
    ] {
        assert!(app.screen().shows(line), "{line}");
    }
    app.press("role:switch[Use a separate review guide model]")
        .expect("turn on");
    let writes = writes_of(&mut app, "reviewGuideModelSelection");
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(writes[0]["instanceId"].is_string(), "{writes:?}");
}

/// Opens the only model picker on the page and checks it offers just the model that writes text.
fn picker_offers_only_text_models(app: &mut Headless) {
    app.wait_for("role:button[GPT Fixture]")
        .expect("the picker trigger");
    app.press("role:button[GPT Fixture]")
        .expect("open the picker");
    app.wait_for("role:button[GPT Fixture, Codex]")
        .expect("the text model");
    assert!(
        !app.screen()
            .matches("role:button[/Image Fixture/]")
            .expect("selector"),
        "a model that can't write text is offered"
    );
    assert!(!app.screen().shows("Image Fixture"));
}

/// The writer picker lists text generation models only, as `getTextGenerationModelOptionsByInstance`.
#[test]
fn the_writer_picker_offers_only_text_generation_models() {
    let mut app = start_extra(
        DESKTOP,
        Extra {
            writer_model: true,
            ..Extra::default()
        },
        false,
        false,
    );
    app.scroll("id:settings-page-content", px(1600.0))
        .expect("reach writing settings");
    if !app
        .screen()
        .matches("role:switch[Use a separate source control writer model]")
        .expect("selector")
    {
        app.press("role:button[/Advanced/]")
            .expect("show advanced settings");
    }
    picker_offers_only_text_models(&mut app);
}

/// The review guide picker lists text generation models only.
#[test]
fn the_review_guide_picker_offers_only_text_generation_models() {
    let mut app = start_extra(
        DESKTOP,
        Extra {
            guide_model: true,
            ..Extra::default()
        },
        false,
        false,
    );
    app.scroll("id:settings-page-content", px(1600.0))
        .expect("reach writing settings");
    picker_offers_only_text_models(&mut app);
}

/// One save at a time: Return twice, then leaving the field, while the save is pending sends
/// the email once.
#[test]
fn a_bitbucket_email_is_sent_once_while_its_save_is_pending() {
    let mut app = start_extra(DESKTOP, forges(), false, true);
    expand(&mut app, "Bitbucket");
    let field = "label:Atlassian account email";
    app.wait_for(field).expect("the email field");
    app.clear(field).expect("clear the email");
    app.type_text(field, "you@example.com")
        .expect("type an email");
    app.press_keys(&["enter", "enter"]).expect("commit twice");
    // Leaving the field commits too; the pending save refuses it.
    app.type_text("label:API token", "")
        .expect("move focus away");
    assert_eq!(
        host_patches(&mut app, "bitbucket"),
        [json!({"email": "you@example.com"})]
    );
}
