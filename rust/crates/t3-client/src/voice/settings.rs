//! Voice settings domain rules: cloud credential/model validation, language & model catalog
//! filtering, vocabulary normalization, microphone ordering, and bounded level-meter / loopback
//! capture (`VoiceSettingsPanel.tsx`, `CloudVoiceConfiguration.tsx`, `SpeechLanguageSelect.tsx`,
//! `SpeechModelComparison.tsx`, `speechModelBrowser.ts`, `MicrophoneOrderList.tsx`,
//! `MicrophoneTest.tsx`, `pcmWorklet.ts`, `microphoneOrder.ts`, `speech.ts`).

use crate::platform::HostMicrophone;
use std::collections::BTreeSet;
use t3_contracts::{
    base_schemas::EnvironmentId,
    server::ServerConfig,
    settings::{
        ClientSettingsSchema, VoiceMicrophoneEntry, VoiceMicrophoneEntryMember1,
        VoiceMicrophoneEntryMember1Kind, VoiceMicrophoneEntryMember2,
        VoiceMicrophoneEntryMember2Kind, VoiceTranscriptionDestination,
        VoiceTranscriptionDestinationMember1, VoiceTranscriptionDestinationMember1Kind,
        VoiceTranscriptionDestinationMember2, VoiceTranscriptionDestinationMember2Kind,
        VoiceTranscriptionDestinationMember2Provider, VoiceTranscriptionDestinationMember3,
        VoiceTranscriptionDestinationMember3Kind, VoiceTranscriptionDestinationMember3Provider,
    },
    speech::{
        CloudSpeechProvider, EnvironmentSpeechModel, EnvironmentSpeechModelState,
        SpeechBenchmarkTier, SpeechCustomWord,
    },
};
use unicode_normalization::UnicodeNormalization;

pub const MAX_CLOUD_SPEECH_API_KEY_LEN: usize = 4096;
pub const MAX_CLOUD_SPEECH_MODEL_ID_LEN: usize = 160;
pub const MIN_CLOUD_SPEECH_MODEL_ID_LEN: usize = 3;
pub const MAX_CUSTOM_WORDS: usize = 100;
pub const MAX_CUSTOM_WORD_LEN: usize = 50;
pub const MAX_CUSTOM_WORD_ALIASES: usize = 8;
pub const MAX_CORRECTION_WORD_LEN: usize = 50;
pub const MAX_CUSTOM_PROMPT_LEN: usize = 10_000;
pub const LOOPBACK_SECONDS: u32 = 10;
pub const LEVEL_METER_HZ: u32 = 20;

pub const CLOUD_SPEECH_LANGUAGES: &[&str] = &[
    "ar", "bg", "ca", "cs", "da", "de", "el", "en", "es", "fa", "fi", "fr", "hi", "hr", "hu", "id",
    "it", "ja", "ko", "mk", "ms", "nl", "pl", "pt", "ro", "ru", "sk", "sv", "th", "tr", "uk", "ur",
    "vi", "zh",
];

const COMMON_SPEECH_LANGUAGES: &[&str] = &[
    "en", "zh", "hi", "es", "fr", "bn", "pt", "id", "ur", "ru", "de", "ja", "mr", "vi", "te", "sw",
    "ha", "tr", "tl", "ta", "jw", "ko", "am", "th", "it", "gu", "kn", "yo",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpeechModelSort {
    #[default]
    Recommended,
    Size,
    Accuracy,
    Speed,
}

#[derive(Clone, Debug)]
pub struct SpeechModelFilter<'a> {
    pub search: &'a str,
    pub languages: &'a [String],
    pub downloaded_only: bool,
    pub sort: SpeechModelSort,
    pub accuracy_language: &'a str,
    pub benchmark_tier: SpeechBenchmarkTier,
}

pub fn system_default_microphone() -> VoiceMicrophoneEntry {
    VoiceMicrophoneEntry::Default1(Box::new(VoiceMicrophoneEntryMember1 {
        kind: VoiceMicrophoneEntryMember1Kind::Default,
    }))
}

pub fn device_microphone(
    device_id: impl Into<String>,
    label: impl Into<String>,
) -> VoiceMicrophoneEntry {
    VoiceMicrophoneEntry::Device2(Box::new(VoiceMicrophoneEntryMember2 {
        kind: VoiceMicrophoneEntryMember2Kind::Device,
        device_id: device_id.into(),
        label: label.into(),
    }))
}

pub fn environment_destination(environment_id: EnvironmentId) -> VoiceTranscriptionDestination {
    VoiceTranscriptionDestination::Environment1(Box::new(VoiceTranscriptionDestinationMember1 {
        kind: VoiceTranscriptionDestinationMember1Kind::Environment,
        environment_id,
    }))
}

pub fn fixed_cloud_destination(
    environment_id: EnvironmentId,
    provider: VoiceTranscriptionDestinationMember2Provider,
) -> VoiceTranscriptionDestination {
    VoiceTranscriptionDestination::Cloud2(Box::new(VoiceTranscriptionDestinationMember2 {
        kind: VoiceTranscriptionDestinationMember2Kind::Cloud,
        environment_id,
        provider,
    }))
}

pub fn openrouter_destination(
    environment_id: EnvironmentId,
    model: impl Into<String>,
) -> VoiceTranscriptionDestination {
    VoiceTranscriptionDestination::Cloud3(Box::new(VoiceTranscriptionDestinationMember3 {
        kind: VoiceTranscriptionDestinationMember3Kind::Cloud,
        environment_id,
        provider: VoiceTranscriptionDestinationMember3Provider::Openrouter,
        model: model.into(),
    }))
}

pub fn destination_environment_id(destination: &VoiceTranscriptionDestination) -> &EnvironmentId {
    match destination {
        VoiceTranscriptionDestination::Environment1(inner) => &inner.environment_id,
        VoiceTranscriptionDestination::Cloud2(inner) => &inner.environment_id,
        VoiceTranscriptionDestination::Cloud3(inner) => &inner.environment_id,
    }
}

pub fn destination_cloud_provider(
    destination: &VoiceTranscriptionDestination,
) -> Option<CloudSpeechProvider> {
    match destination {
        VoiceTranscriptionDestination::Environment1(_) => None,
        VoiceTranscriptionDestination::Cloud2(inner) => Some(match inner.provider {
            VoiceTranscriptionDestinationMember2Provider::Openai => CloudSpeechProvider::Openai,
            VoiceTranscriptionDestinationMember2Provider::Xai => CloudSpeechProvider::Xai,
        }),
        VoiceTranscriptionDestination::Cloud3(_) => Some(CloudSpeechProvider::Openrouter),
    }
}

pub fn destination_openrouter_model(destination: &VoiceTranscriptionDestination) -> Option<&str> {
    match destination {
        VoiceTranscriptionDestination::Cloud3(inner) => Some(inner.model.as_str()),
        _ => None,
    }
}

pub fn cloud_speech_label(provider: &CloudSpeechProvider) -> &'static str {
    match provider {
        CloudSpeechProvider::Openai => "OpenAI",
        CloudSpeechProvider::Xai => "Grok Voice Transcribe",
        CloudSpeechProvider::Openrouter => "OpenRouter",
    }
}

pub fn cloud_speech_company(provider: &CloudSpeechProvider) -> &'static str {
    match provider {
        CloudSpeechProvider::Openai => "OpenAI",
        CloudSpeechProvider::Xai => "xAI",
        CloudSpeechProvider::Openrouter => "OpenRouter",
    }
}

pub fn cloud_speech_disclosure(provider: &CloudSpeechProvider, environment_label: &str) -> String {
    match provider {
        CloudSpeechProvider::Openrouter => format!(
            "After you stop, {environment_label} sends the recording to OpenRouter. OpenRouter chooses who runs your model. T3 requests zero data retention; your OpenRouter account may allow safety retention."
        ),
        _ => format!(
            "After you stop, {environment_label} sends your recording and vocabulary hints, including project names, to {}.",
            cloud_speech_company(provider)
        ),
    }
}

fn has_scheme_prefix(value: &str) -> bool {
    let Some((scheme, _)) = value.split_once("://") else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

/// Validates a literal `CloudSpeechApiKey` (`packages/contracts/src/speech.ts`):
/// trimmed non-empty, <= 4096 bytes, printable ASCII `[!-~]+`, and not a `<scheme>://` URL or
/// secret reference such as `op://...`.
pub fn valid_cloud_speech_api_key(raw: &str) -> Option<String> {
    let trimmed = t3_contracts::wire::trim_js(raw);
    if trimmed.is_empty()
        || trimmed.len() > MAX_CLOUD_SPEECH_API_KEY_LEN
        || !trimmed.bytes().all(|b| (0x21..=0x7E).contains(&b))
        || has_scheme_prefix(trimmed)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Validates an OpenRouter `CloudSpeechModelId` (`packages/contracts/src/speech.ts`):
/// `3..=160` chars, exact `author/model` slug (`/^(?!openrouter\/)[a-z\d][a-z\d.-]*\/[a-z\d][a-z\d._-]*$/i`).
pub fn valid_cloud_speech_model_id(raw: &str) -> bool {
    if !(MIN_CLOUD_SPEECH_MODEL_ID_LEN..=MAX_CLOUD_SPEECH_MODEL_ID_LEN).contains(&raw.len()) {
        return false;
    }
    if raw
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("openrouter/"))
    {
        return false;
    }
    let Some((author, model)) = raw.split_once('/') else {
        return false;
    };
    if model.contains('/') {
        return false;
    }
    let mut author_bytes = author.bytes();
    let valid_author = author_bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && author_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    let mut model_bytes = model.bytes();
    let valid_model = model_bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && model_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    valid_author && valid_model
}

/// `configuredSecretSources`: the environment's 1Password providers, on servers that accept
/// secret references.
pub fn configured_secret_sources(config: &ServerConfig) -> Vec<(String, String)> {
    if config.secret_references != Some(true) {
        return Vec::new();
    }
    config
        .settings
        .secret_providers
        .iter()
        .filter(|(_, provider)| provider.kind == "one_password")
        .map(|(id, provider)| (id.0.clone(), provider.label.0.clone()))
        .collect()
}

/// Exact English display names matching `new Intl.DisplayNames(["en"], { type: "language" })`.
pub fn speech_language_label(code: &str) -> String {
    let known = match code {
        "af" => Some("Afrikaans"),
        "am" => Some("Amharic"),
        "ar" => Some("Arabic"),
        "as" => Some("Assamese"),
        "az" => Some("Azerbaijani"),
        "ba" => Some("Bashkir"),
        "be" => Some("Belarusian"),
        "bg" => Some("Bulgarian"),
        "bn" => Some("Bangla"),
        "bo" => Some("Tibetan"),
        "br" => Some("Breton"),
        "bs" => Some("Bosnian"),
        "ca" => Some("Catalan"),
        "cs" => Some("Czech"),
        "cy" => Some("Welsh"),
        "da" => Some("Danish"),
        "de" => Some("German"),
        "el" => Some("Greek"),
        "en" => Some("English"),
        "es" => Some("Spanish"),
        "et" => Some("Estonian"),
        "eu" => Some("Basque"),
        "fa" => Some("Persian"),
        "fi" => Some("Finnish"),
        "fil" => Some("Filipino"),
        "fo" => Some("Faroese"),
        "fr" => Some("French"),
        "ga" => Some("Irish"),
        "gl" => Some("Galician"),
        "gu" => Some("Gujarati"),
        "ha" => Some("Hausa"),
        "haw" => Some("Hawaiian"),
        "he" => Some("Hebrew"),
        "hi" => Some("Hindi"),
        "hr" => Some("Croatian"),
        "ht" => Some("Haitian Creole"),
        "hu" => Some("Hungarian"),
        "hy" => Some("Armenian"),
        "id" => Some("Indonesian"),
        "is" => Some("Icelandic"),
        "it" => Some("Italian"),
        "ja" => Some("Japanese"),
        "jw" => Some("Javanese"),
        "ka" => Some("Georgian"),
        "kk" => Some("Kazakh"),
        "km" => Some("Khmer"),
        "kn" => Some("Kannada"),
        "ko" => Some("Korean"),
        "la" => Some("Latin"),
        "lb" => Some("Luxembourgish"),
        "ln" => Some("Lingala"),
        "lo" => Some("Lao"),
        "lt" => Some("Lithuanian"),
        "lv" => Some("Latvian"),
        "mg" => Some("Malagasy"),
        "mi" => Some("Māori"),
        "mk" => Some("Macedonian"),
        "ml" => Some("Malayalam"),
        "mn" => Some("Mongolian"),
        "mr" => Some("Marathi"),
        "ms" => Some("Malay"),
        "mt" => Some("Maltese"),
        "my" => Some("Burmese"),
        "nb" => Some("Norwegian Bokmål"),
        "ne" => Some("Nepali"),
        "nl" => Some("Dutch"),
        "nn" => Some("Norwegian Nynorsk"),
        "no" => Some("Norwegian"),
        "oc" => Some("Occitan"),
        "pa" => Some("Punjabi"),
        "pl" => Some("Polish"),
        "ps" => Some("Pashto"),
        "pt" => Some("Portuguese"),
        "ro" => Some("Romanian"),
        "ru" => Some("Russian"),
        "sa" => Some("Sanskrit"),
        "sd" => Some("Sindhi"),
        "si" => Some("Sinhala"),
        "sk" => Some("Slovak"),
        "sl" => Some("Slovenian"),
        "sn" => Some("Shona"),
        "so" => Some("Somali"),
        "sq" => Some("Albanian"),
        "sr" => Some("Serbian"),
        "su" => Some("Sundanese"),
        "sv" => Some("Swedish"),
        "sw" => Some("Swahili"),
        "ta" => Some("Tamil"),
        "te" => Some("Telugu"),
        "tg" => Some("Tajik"),
        "th" => Some("Thai"),
        "tk" => Some("Turkmen"),
        "tl" => Some("Filipino"),
        "tr" => Some("Turkish"),
        "tt" => Some("Tatar"),
        "uk" => Some("Ukrainian"),
        "ur" => Some("Urdu"),
        "uz" => Some("Uzbek"),
        "vi" => Some("Vietnamese"),
        "yi" => Some("Yiddish"),
        "yo" => Some("Yoruba"),
        "yue" => Some("Cantonese"),
        "zh" => Some("Chinese"),
        _ => None,
    };
    known.map_or_else(|| code.to_owned(), str::to_owned)
}

pub fn effective_speech_language(
    languages: &[String],
    supports_detection: bool,
    intent: &str,
) -> String {
    if languages.len() == 1 {
        return languages[0].clone();
    }
    if intent != "auto" && languages.iter().any(|lang| lang == intent) {
        return intent.to_owned();
    }
    if supports_detection {
        return "auto".to_owned();
    }
    languages
        .iter()
        .find(|lang| lang.as_str() == "en")
        .or_else(|| languages.first())
        .cloned()
        .unwrap_or_else(|| "auto".to_owned())
}

pub fn speech_language_trigger_label(
    languages: &[String],
    supports_detection: bool,
    preference: &str,
) -> (String, Option<String>) {
    let resolved = effective_speech_language(languages, supports_detection, preference);
    let effective_label = if resolved == "auto" {
        "Auto-detect".to_owned()
    } else {
        speech_language_label(&resolved)
    };
    let unavailable = (preference != "auto" && preference != resolved)
        .then(|| format!("{} unavailable", speech_language_label(preference)));
    let trigger = if let Some(unavailable) = &unavailable {
        format!("{effective_label} ({unavailable})")
    } else if preference == "auto" && resolved != "auto" {
        format!("Auto ({effective_label})")
    } else {
        effective_label
    };
    (trigger, unavailable)
}

pub fn order_speech_languages(languages: &[String], preferred: &[String]) -> Vec<String> {
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    for code in preferred
        .iter()
        .map(String::as_str)
        .chain(COMMON_SPEECH_LANGUAGES.iter().copied())
    {
        if seen.insert(code.to_owned()) {
            order.push(code.to_owned());
        }
    }
    let rank = |code: &str| order.iter().position(|c| c == code).unwrap_or(order.len());
    let mut sorted = languages.to_vec();
    sorted.sort_by(|left, right| {
        rank(left)
            .cmp(&rank(right))
            .then_with(|| speech_language_label(left).cmp(&speech_language_label(right)))
    });
    sorted
}

fn model_sort_order(model: &EnvironmentSpeechModel) -> u8 {
    if model.active {
        0
    } else if model.state == EnvironmentSpeechModelState::Installed {
        1
    } else if matches!(
        model.state,
        EnvironmentSpeechModelState::Downloading | EnvironmentSpeechModelState::Verifying
    ) {
        2
    } else if model.recommended {
        3
    } else {
        4
    }
}

/// `ModelBenchmarks`' speed for `tier`: a server too old to report CPU speed, no
/// benchmark, or seconds per 30 s of audio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BenchmarkSpeed {
    UpdateServer,
    NotBenchmarked,
    Seconds(f64),
}

pub fn benchmark_speed(
    model: &EnvironmentSpeechModel,
    tier: &SpeechBenchmarkTier,
) -> BenchmarkSpeed {
    let Some(benchmark) = model.benchmark.as_ref() else {
        return BenchmarkSpeed::NotBenchmarked;
    };
    let seconds = match tier {
        SpeechBenchmarkTier::Accelerated => benchmark.seconds_per30s.as_ref(),
        SpeechBenchmarkTier::Cpu => match &benchmark.cpu_seconds_per30s {
            None => return BenchmarkSpeed::UpdateServer,
            Some(seconds) => seconds.as_ref(),
        },
    };
    seconds.map_or(BenchmarkSpeed::NotBenchmarked, |seconds| {
        BenchmarkSpeed::Seconds(seconds.value())
    })
}

pub fn filter_speech_models(
    models: &[EnvironmentSpeechModel],
    filter: &SpeechModelFilter<'_>,
) -> Vec<EnvironmentSpeechModel> {
    let query = filter.search.trim().to_lowercase();
    let score = |model: &EnvironmentSpeechModel| -> f64 {
        match filter.sort {
            SpeechModelSort::Size => model.size.value(),
            SpeechModelSort::Accuracy => model
                .benchmark
                .as_ref()
                .and_then(|b| b.accuracy.get(filter.accuracy_language))
                .map_or(f64::INFINITY, |a| a.error_percent.value()),
            SpeechModelSort::Speed => match benchmark_speed(model, &filter.benchmark_tier) {
                BenchmarkSpeed::Seconds(seconds) => seconds,
                _ => f64::INFINITY,
            },
            SpeechModelSort::Recommended => f64::from(model_sort_order(model)),
        }
    };
    let mut filtered: Vec<EnvironmentSpeechModel> = models
        .iter()
        .filter(|model| {
            filter
                .languages
                .iter()
                .all(|lang| model.languages.contains(lang))
                && (!filter.downloaded_only
                    || model.state == EnvironmentSpeechModelState::Installed)
                && (query.is_empty()
                    || format!("{} {}", model.name, model.description)
                        .to_lowercase()
                        .contains(&query))
        })
        .cloned()
        .collect();
    filtered.sort_by(|left, right| {
        score(left)
            .total_cmp(&score(right))
            .then_with(|| model_sort_order(left).cmp(&model_sort_order(right)))
    });
    filtered
}

pub fn normalize_dictionary_term(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .nfc()
        .collect()
}

pub fn parse_dictionary_terms(existing: &[SpeechCustomWord], draft: &str) -> Option<Vec<String>> {
    let mut seen: BTreeSet<String> = existing
        .iter()
        .flat_map(|entry| {
            std::iter::once(entry.term.as_str()).chain(entry.aliases.iter().map(String::as_str))
        })
        .map(|s| s.to_lowercase())
        .collect();
    let terms: Vec<String> = draft
        .split([',', '\n'])
        .map(normalize_dictionary_term)
        .filter(|term| {
            let key = term.to_lowercase();
            !key.is_empty() && seen.insert(key)
        })
        .collect();
    if terms.is_empty()
        || terms
            .iter()
            .any(|t| t.encode_utf16().count() > MAX_CUSTOM_WORD_LEN)
        || existing.len() + terms.len() > MAX_CUSTOM_WORDS
    {
        return None;
    }
    Some(terms)
}

pub fn validate_dictionary_alias(
    existing: &[SpeechCustomWord],
    term: &str,
    draft: &str,
) -> Option<String> {
    let entry = existing.iter().find(|e| e.term == term)?;
    if entry.aliases.len() >= MAX_CUSTOM_WORD_ALIASES {
        return None;
    }
    let normalized = normalize_dictionary_term(draft);
    if normalized.is_empty() || normalized.encode_utf16().count() > MAX_CUSTOM_WORD_LEN {
        return None;
    }
    let spellings: BTreeSet<String> = existing
        .iter()
        .flat_map(|e| std::iter::once(e.term.as_str()).chain(e.aliases.iter().map(String::as_str)))
        .map(|s| s.to_lowercase())
        .collect();
    if spellings.contains(&normalized.to_lowercase()) {
        return None;
    }
    Some(normalized)
}

pub fn is_system_default_device_id(id: &str) -> bool {
    matches!(id, "" | "default" | "communications")
}

pub fn microphone_entry_key(entry: &VoiceMicrophoneEntry) -> String {
    match entry {
        VoiceMicrophoneEntry::Default1(_) => "default".to_owned(),
        VoiceMicrophoneEntry::Device2(device) => format!("device:{}", device.device_id),
    }
}

pub fn microphone_order(settings: &ClientSettingsSchema) -> Vec<VoiceMicrophoneEntry> {
    if settings.voice_microphones.is_empty() {
        return if settings.voice_microphone.is_empty() {
            vec![system_default_microphone()]
        } else {
            vec![
                device_microphone(settings.voice_microphone.clone(), ""),
                system_default_microphone(),
            ]
        };
    }
    let mut keys = BTreeSet::new();
    let mut order: Vec<VoiceMicrophoneEntry> = settings
        .voice_microphones
        .iter()
        .filter(|entry| keys.insert(microphone_entry_key(entry)))
        .cloned()
        .collect();
    if !keys.contains("default") {
        order.push(system_default_microphone());
    }
    order
}

pub fn remember_microphones(
    order: &[VoiceMicrophoneEntry],
    devices: &[HostMicrophone],
) -> Vec<VoiceMicrophoneEntry> {
    let mut next: Option<Vec<VoiceMicrophoneEntry>> = None;
    let mut insert_at = order
        .iter()
        .position(|entry| matches!(entry, VoiceMicrophoneEntry::Default1(_)))
        .map_or(0, |idx| idx + 1);
    for device in devices {
        if device.label.is_empty() || is_system_default_device_id(&device.device_id) {
            continue;
        }
        let current = next.as_deref().unwrap_or(order);
        let index = current.iter().position(|entry| {
            matches!(entry, VoiceMicrophoneEntry::Device2(d) if d.device_id == device.device_id)
        });
        if let Some(idx) = index
            && let VoiceMicrophoneEntry::Device2(existing) = &current[idx]
            && existing.label == device.label
        {
            continue;
        }
        let buf = next.get_or_insert_with(|| order.to_vec());
        let updated = device_microphone(device.device_id.clone(), device.label.clone());
        if let Some(idx) = index {
            buf[idx] = updated;
        } else {
            let pos = insert_at.min(buf.len());
            buf.insert(pos, updated);
            insert_at += 1;
        }
    }
    next.unwrap_or_else(|| order.to_vec())
}

pub fn preferred_microphone(
    order: &[VoiceMicrophoneEntry],
    devices: &[HostMicrophone],
) -> VoiceMicrophoneEntry {
    // Before microphone permission, device IDs stay hidden; honor the saved first entry.
    if devices.iter().all(|d| d.device_id.is_empty()) {
        return order
            .first()
            .cloned()
            .unwrap_or_else(system_default_microphone);
    }
    order
        .iter()
        .find(|entry| match entry {
            VoiceMicrophoneEntry::Default1(_) => true,
            VoiceMicrophoneEntry::Device2(d) => devices
                .iter()
                .any(|candidate| candidate.device_id == d.device_id),
        })
        .cloned()
        .unwrap_or_else(system_default_microphone)
}

/// The device id to record from, empty for the system default.
pub fn preferred_microphone_id(
    order: &[VoiceMicrophoneEntry],
    devices: &[HostMicrophone],
) -> String {
    match preferred_microphone(order, devices) {
        VoiceMicrophoneEntry::Default1(_) => String::new(),
        VoiceMicrophoneEntry::Device2(device) => device.device_id,
    }
}

pub fn move_microphone(
    order: &[VoiceMicrophoneEntry],
    key: &str,
    steps: isize,
) -> Vec<VoiceMicrophoneEntry> {
    let Some(from) = order.iter().position(|e| microphone_entry_key(e) == key) else {
        return order.to_vec();
    };
    if order.is_empty() {
        return Vec::new();
    }
    let max_idx = (order.len() - 1) as isize;
    let to = (from as isize + steps).clamp(0, max_idx) as usize;
    if from == to {
        return order.to_vec();
    }
    let mut next = order.to_vec();
    let item = next.remove(from);
    next.insert(to, item);
    next
}

pub fn forget_microphone(order: &[VoiceMicrophoneEntry], key: &str) -> Vec<VoiceMicrophoneEntry> {
    if key == "default" {
        return order.to_vec();
    }
    order
        .iter()
        .filter(|entry| microphone_entry_key(entry) != key)
        .cloned()
        .collect()
}

/// The input level as `pcmWorklet.ts` meters it: RMS over each twentieth of a second, scaled by
/// four, then smoothed (fast attack, slower release). Updates come at most 20 times per second
/// of audio, and the meter keeps no samples.
#[derive(Clone, Debug)]
pub struct LevelMeter {
    sample_rate: f64,
    samples: u32,
    energy: f64,
    level: f64,
}

impl LevelMeter {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: f64::from(sample_rate.max(1)),
            samples: 0,
            energy: 0.0,
            level: 0.0,
        }
    }

    /// Meters `samples` and returns the latest level when at least one window completed.
    pub fn push(&mut self, samples: &[f32]) -> Option<f32> {
        let mut latest = None;
        for &sample in samples {
            let sample = if sample.is_finite() {
                f64::from(sample)
            } else {
                0.0
            };
            self.energy += sample * sample;
            self.samples += 1;
            if f64::from(self.samples) >= self.sample_rate / f64::from(LEVEL_METER_HZ) {
                let count = f64::from(self.samples);
                let target = ((self.energy / count).sqrt() * 4.0).min(1.0);
                let time_constant = if target > self.level { 0.075 } else { 0.2 };
                let decay = (-count / self.sample_rate / time_constant).exp();
                self.level = target + (self.level - target) * decay;
                self.energy = 0.0;
                self.samples = 0;
                latest = Some(self.level as f32);
            }
        }
        latest
    }
}

/// Sample rates a host may report; anything else fails the test instead of misplaying it.
pub const MICROPHONE_SAMPLE_RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;

/// The microphone test's recording: at most [`LOOPBACK_SECONDS`] of 16-bit mono PCM, so at
/// most 3.84 MB at the highest sample rate a host may report.
pub struct LoopbackRecorder {
    sample_rate: u32,
    max_samples: usize,
    samples: Vec<i16>,
    meter: LevelMeter,
}

impl LoopbackRecorder {
    pub fn new(sample_rate: u32) -> Option<Self> {
        MICROPHONE_SAMPLE_RATES
            .contains(&sample_rate)
            .then(|| Self {
                sample_rate,
                max_samples: sample_rate as usize * LOOPBACK_SECONDS as usize,
                samples: Vec::new(),
                meter: LevelMeter::new(sample_rate),
            })
    }

    /// Keeps what fits in the limit; returns the latest level and whether the limit is reached.
    pub fn push(&mut self, chunk: &[f32]) -> (Option<f32>, bool) {
        let room = self.max_samples - self.samples.len();
        let accepted = &chunk[..chunk.len().min(room)];
        self.samples.extend(accepted.iter().map(|&sample| {
            let sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            (sample * if sample < 0.0 { 32_768.0 } else { 32_767.0 }).round() as i16
        }));
        let level = self.meter.push(accepted);
        (level, self.samples.len() >= self.max_samples)
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.samples.len() as f64 / f64::from(self.sample_rate)
    }

    pub fn max_samples(&self) -> usize {
        self.max_samples
    }

    /// The recording as WAV, or `None` when nothing was recorded.
    pub fn finish(self) -> Option<LoopbackRecording> {
        (!self.samples.is_empty()).then(|| LoopbackRecording {
            duration: self.elapsed_seconds(),
            wav: encode_mono_i16_wav(self.sample_rate, &self.samples),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoopbackRecording {
    pub duration: f64,
    pub wav: Vec<u8>,
}

pub fn encode_mono_i16_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(
        id: &str,
        state: &str,
        recommended: bool,
        size: u64,
        wer: Option<f64>,
    ) -> EnvironmentSpeechModel {
        let mut value = json!({
            "id": id, "name": id, "description": format!("{id} model"), "size": size,
            "languages": ["en", "fr"], "accuracy": 1, "speed": 1,
            "recommended": recommended, "supportsStreaming": false,
            "supportsLanguageDetection": true, "supportsTranslation": false,
            "active": false, "state": state
        });
        if let Some(wer) = wer {
            value["benchmark"] = json!({
                "accuracy": {"en": {"grade": "A", "errorPercent": wer}},
                "secondsPer30s": {"accelerated": wer}
            });
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn api_keys_are_trimmed_ascii_and_never_urls_or_references() {
        assert_eq!(
            valid_cloud_speech_api_key("  sk-abc  ").as_deref(),
            Some("sk-abc")
        );
        assert_eq!(valid_cloud_speech_api_key("   "), None);
        assert_eq!(valid_cloud_speech_api_key("https://x.test/k"), None);
        assert_eq!(valid_cloud_speech_api_key("op://vault/item/key"), None);
        assert_eq!(valid_cloud_speech_api_key("sk key"), None);
        assert_eq!(valid_cloud_speech_api_key("clé"), None);
        assert!(valid_cloud_speech_api_key(&"k".repeat(4096)).is_some());
        assert_eq!(valid_cloud_speech_api_key(&"k".repeat(4097)), None);
        // Only a leading `scheme://` is refused.
        assert!(valid_cloud_speech_api_key("s+k.v-1://x").is_none());
        assert!(valid_cloud_speech_api_key("sk_1://x").is_some());
        assert!(valid_cloud_speech_api_key("1sk://x").is_some());
    }

    #[test]
    fn openrouter_model_ids_are_author_slash_model() {
        assert!(valid_cloud_speech_model_id("openai/whisper-1"));
        assert!(valid_cloud_speech_model_id("A.b-c/d_e.f"));
        assert!(!valid_cloud_speech_model_id("openrouter/auto"));
        assert!(!valid_cloud_speech_model_id("OpenRouter/auto"));
        assert!(!valid_cloud_speech_model_id("whisper"));
        assert!(!valid_cloud_speech_model_id("a/b/c"));
        assert!(!valid_cloud_speech_model_id("-a/b"));
        assert!(!valid_cloud_speech_model_id(&format!(
            "a/{}",
            "b".repeat(159)
        )));
    }

    #[test]
    fn labels_and_disclosures_match_the_web() {
        assert_eq!(
            cloud_speech_label(&CloudSpeechProvider::Xai),
            "Grok Voice Transcribe"
        );
        assert_eq!(cloud_speech_company(&CloudSpeechProvider::Xai), "xAI");
        assert_eq!(
            cloud_speech_disclosure(&CloudSpeechProvider::Openai, "Box"),
            "After you stop, Box sends your recording and vocabulary hints, including project names, to OpenAI."
        );
    }

    #[test]
    fn language_resolution_and_trigger_labels() {
        let both = vec!["en".to_owned(), "fr".to_owned()];
        assert_eq!(effective_speech_language(&both, true, "fr"), "fr");
        assert_eq!(effective_speech_language(&both, true, "de"), "auto");
        assert_eq!(effective_speech_language(&both, false, "de"), "en");
        assert_eq!(
            effective_speech_language(&["fr".to_owned()], true, "auto"),
            "fr"
        );
        assert_eq!(
            speech_language_trigger_label(&both, false, "de").0,
            "English (German unavailable)"
        );
        assert_eq!(
            speech_language_trigger_label(&["fr".to_owned()], false, "auto").0,
            "Auto (French)"
        );
        assert_eq!(
            order_speech_languages(&["fr".into(), "en".into(), "de".into()], &["de".into()]),
            vec!["de", "en", "fr"]
        );
    }

    #[test]
    fn models_filter_and_sort_like_the_browser() {
        let models = vec![
            model("big", "downloadable", false, 900, Some(3.0)),
            model("tiny", "installed", false, 50, Some(9.0)),
            model("rec", "downloadable", true, 300, None),
        ];
        let filter = |sort, downloaded_only| SpeechModelFilter {
            search: "",
            languages: &[],
            downloaded_only,
            sort,
            accuracy_language: "en",
            benchmark_tier: SpeechBenchmarkTier::Accelerated,
        };
        let ids =
            |list: Vec<EnvironmentSpeechModel>| list.into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            ids(filter_speech_models(
                &models,
                &filter(SpeechModelSort::Recommended, false)
            )),
            ["tiny", "rec", "big"]
        );
        assert_eq!(
            ids(filter_speech_models(
                &models,
                &filter(SpeechModelSort::Size, false)
            )),
            ["tiny", "rec", "big"]
        );
        assert_eq!(
            ids(filter_speech_models(
                &models,
                &filter(SpeechModelSort::Accuracy, false)
            )),
            ["big", "tiny", "rec"]
        );
        assert_eq!(
            ids(filter_speech_models(
                &models,
                &filter(SpeechModelSort::Recommended, true)
            )),
            ["tiny"]
        );
        assert_eq!(
            benchmark_speed(&models[2], &SpeechBenchmarkTier::Cpu),
            BenchmarkSpeed::NotBenchmarked
        );
        assert_eq!(
            benchmark_speed(&models[0], &SpeechBenchmarkTier::Cpu),
            BenchmarkSpeed::UpdateServer
        );
    }

    #[test]
    fn dictionary_terms_are_normalized_deduplicated_and_bounded() {
        let existing = vec![SpeechCustomWord {
            term: "Bun".into(),
            aliases: vec!["bunn".into()],
        }];
        assert_eq!(
            parse_dictionary_terms(&existing, " Tauri ,tauri,\n Rust  Lang "),
            Some(vec!["Tauri".into(), "Rust Lang".into()])
        );
        assert_eq!(parse_dictionary_terms(&existing, "bun, BUNN"), None);
        assert_eq!(parse_dictionary_terms(&existing, &"x".repeat(51)), None);
        let full: Vec<_> = (0..100)
            .map(|i| SpeechCustomWord {
                term: format!("t{i}"),
                aliases: vec![],
            })
            .collect();
        assert_eq!(parse_dictionary_terms(&full, "new"), None);
        assert_eq!(
            validate_dictionary_alias(&existing, "Bun", " bun js ").as_deref(),
            Some("bun js")
        );
        assert_eq!(validate_dictionary_alias(&existing, "Bun", "BUNN"), None);
        let aliases = |count: usize| {
            vec![SpeechCustomWord {
                term: "Bun".into(),
                aliases: (0..count).map(|i| format!("a{i}")).collect(),
            }]
        };
        assert_eq!(
            validate_dictionary_alias(&aliases(MAX_CUSTOM_WORD_ALIASES - 1), "Bun", "last")
                .as_deref(),
            Some("last")
        );
        assert_eq!(
            validate_dictionary_alias(&aliases(MAX_CUSTOM_WORD_ALIASES), "Bun", "extra"),
            None
        );
    }

    #[test]
    fn microphone_order_keeps_one_default_and_remembers_named_devices() {
        let settings = ClientSettingsSchema::default();
        assert_eq!(
            microphone_order(&settings),
            vec![system_default_microphone()]
        );
        let legacy = ClientSettingsSchema {
            voice_microphone: "old".into(),
            ..ClientSettingsSchema::default()
        };
        assert_eq!(
            microphone_order(&legacy),
            vec![device_microphone("old", ""), system_default_microphone()]
        );
        let devices = vec![
            HostMicrophone {
                device_id: "default".into(),
                label: "Default".into(),
            },
            HostMicrophone {
                device_id: "usb".into(),
                label: "USB".into(),
            },
            HostMicrophone {
                device_id: "".into(),
                label: "".into(),
            },
        ];
        let order = remember_microphones(&[system_default_microphone()], &devices);
        assert_eq!(
            order,
            vec![system_default_microphone(), device_microphone("usb", "USB")]
        );
        assert_eq!(preferred_microphone_id(&order, &devices), "");
        let moved = move_microphone(&order, "device:usb", -5);
        assert_eq!(preferred_microphone_id(&moved, &devices), "usb");
        assert_eq!(
            preferred_microphone_id(&moved, &[]),
            "usb",
            "before permission the saved first is used"
        );
        assert_eq!(forget_microphone(&moved, "default"), moved);
        assert_eq!(
            forget_microphone(&moved, "device:usb"),
            vec![system_default_microphone()]
        );
    }

    #[test]
    fn the_meter_updates_twenty_times_a_second_and_the_recorder_stops_at_ten_seconds() {
        let mut meter = LevelMeter::new(16_000);
        let mut updates = 0;
        for chunk in vec![0.5_f32; 16_000].chunks(100) {
            updates += usize::from(meter.push(chunk).is_some());
        }
        assert_eq!(updates, 20);
        assert!(meter.push(&[f32::NAN; 800]).is_some_and(f32::is_finite));
        assert!(LoopbackRecorder::new(4_000).is_none());
        assert!(LoopbackRecorder::new(400_000).is_none());
        let mut recorder = LoopbackRecorder::new(8_000).unwrap();
        let (_, full) = recorder.push(&vec![2.0; 200_000]);
        assert!(full);
        let recording = recorder.finish().unwrap();
        assert_eq!(recording.duration, 10.0);
        assert_eq!(recording.wav.len(), 44 + 8_000 * 10 * 2);
        assert_eq!(&recording.wav[44..46], &32_767_i16.to_le_bytes());
    }
}
