use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::RwLock;

/// Flat translation map: "nav.dashboard" -> "Dashboard"
pub type Translations = HashMap<String, String>;

/// Last-resort locale for keys missing in both the requested and the
/// configured default locale. Every core and addon string is written in
/// English first, so this locale is complete by construction.
const FALLBACK_LOCALE: &str = "en";

/// Info about a single locale exposed to templates
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocaleInfo {
    pub code: String,
    pub name: String,
    pub native_name: String,
}

impl From<(&String, &crate::config::LocaleInfo)> for LocaleInfo {
    fn from((code, info): (&String, &crate::config::LocaleInfo)) -> Self {
        Self {
            code: code.clone(),
            name: info.name.clone(),
            native_name: info.native_name.clone(),
        }
    }
}

/// i18n configuration
#[derive(Debug, Clone)]
pub struct LocaleConfig {
    pub default: String,
    pub available: Vec<LocaleInfo>,
}

impl From<&crate::config::ConsoleConfig> for LocaleConfig {
    fn from(config: &crate::config::ConsoleConfig) -> Self {
        Self {
            default: config.locale_default.clone(),
            available: config.locales.iter().map(LocaleInfo::from).collect(),
        }
    }
}

/// Resolve the core locales directory.
///
/// Prefers the compile-time source-tree `locales/` (absolute via
/// `CARGO_MANIFEST_DIR`) so development runs work from any working directory;
/// falls back to the CWD-relative `locales/` used in deployment images, where
/// the build-time source path does not exist.
fn default_core_locales_dir() -> String {
    let dev = concat!(env!("CARGO_MANIFEST_DIR"), "/locales");
    if std::path::Path::new(dev).is_dir() {
        dev.to_string()
    } else {
        "locales".to_string()
    }
}

/// Central i18n manager.
///
/// Loads TOML translation files from a base `locales/` directory and from
/// additional addon-provided directories.  All translations are kept in
/// memory as flat `"section.key" -> "value"` maps so lookups are O(1).
pub struct I18n {
    /// lang code -> flat translation map
    translations: DashMap<String, Translations>,
    /// lang code -> fingerprint of its translation map; changes whenever the
    /// served text changes, so it can version the `/locales/<lang>.js` URL
    versions: DashMap<String, String>,
    config: LocaleConfig,
    core_locales_dir: String,
    /// Extra locale directories registered by addons
    addon_locales_dirs: RwLock<Vec<String>>,
}

impl I18n {
    /// Create a new I18n instance and eagerly load translations from disk.
    pub fn new(config: LocaleConfig) -> Self {
        Self::new_with_core_dir(config, default_core_locales_dir())
    }

    fn new_with_core_dir(config: LocaleConfig, core_locales_dir: String) -> Self {
        let i18n = Self {
            translations: DashMap::new(),
            versions: DashMap::new(),
            config,
            core_locales_dir,
            addon_locales_dirs: RwLock::new(vec![]),
        };
        i18n.reload();
        i18n
    }

    // ------------------------------------------------------------------
    // Loading
    // ------------------------------------------------------------------

    /// (Re)load all translations from disk, replacing the current cache.
    ///
    /// Each locale is loaded first (core, then enabled addons on top). Keys
    /// it lacks are then filled from the fallback chain: the configured
    /// default locale, then English. A partial translation, such as an addon
    /// that ships no `de.toml`, therefore shows the fallback text instead of
    /// the raw key, both in server-side `t()` and in the JS map served at
    /// `/locales/<lang>.js`.
    pub fn reload(&self) {
        let addon_dirs = self
            .addon_locales_dirs
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let load = |code: &str, warn_if_missing: bool| {
            let mut flat = Self::load_or_empty(&self.core_locales_dir, code, !warn_if_missing);
            // Merge enabled addon locales on top
            for dir in addon_dirs.iter() {
                Self::merge_locale_dir(&mut flat, dir, code);
            }
            flat
        };

        let mut loaded: HashMap<String, Translations> = self
            .config
            .available
            .iter()
            .map(|info| (info.code.clone(), load(&info.code, true)))
            .collect();

        // Second pass: fill gaps from the fallback chain. English is loaded
        // here even when it is not offered as a selectable locale.
        for fallback in self.fallback_chain() {
            let source = loaded
                .get(&fallback)
                .cloned()
                .unwrap_or_else(|| load(&fallback, false));
            for (code, flat) in loaded.iter_mut() {
                if *code == fallback {
                    continue;
                }
                for (key, value) in &source {
                    flat.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }

        self.translations.clear();
        for (code, flat) in loaded {
            self.translations.insert(code, flat);
        }
        drop(addon_dirs);
        self.refresh_versions();
    }

    /// Locales whose keys fill gaps in every other locale, in priority order:
    /// the configured default, then English.
    fn fallback_chain(&self) -> Vec<String> {
        let mut chain = vec![self.config.default.clone()];
        if self.config.default != FALLBACK_LOCALE {
            chain.push(FALLBACK_LOCALE.to_string());
        }
        chain
    }

    /// Recompute the per-locale fingerprints from the loaded maps.
    fn refresh_versions(&self) {
        self.versions.clear();
        for entry in self.translations.iter() {
            self.versions
                .insert(entry.key().clone(), Self::fingerprint(entry.value()));
        }
    }

    /// Stable fingerprint of a translation map. Entries are sorted first
    /// because `HashMap` iteration order is random. `DefaultHasher::new()`
    /// uses fixed keys, so the same text gives the same value across restarts
    /// of one build and browser caches stay valid.
    fn fingerprint(flat: &Translations) -> String {
        use std::hash::{Hash, Hasher};
        let mut entries: Vec<_> = flat.iter().collect();
        entries.sort();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        entries.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    fn load_or_empty(base_dir: &str, locale: &str, addon: bool) -> Translations {
        match Self::load_file(base_dir, locale) {
            Ok(flat) => flat,
            Err(e) => {
                if addon {
                    tracing::debug!(
                        "i18n: failed to load addon locale {}/{}.toml: {}",
                        base_dir,
                        locale,
                        e
                    );
                } else {
                    tracing::warn!("i18n: failed to load {}/{}.toml: {}", base_dir, locale, e);
                }
                Translations::new()
            }
        }
    }

    fn merge_locale_dir(flat: &mut Translations, dir: &str, locale: &str) {
        flat.extend(Self::load_or_empty(dir, locale, true));
    }

    /// Load a single `{base_dir}/{locale}.toml` file and flatten it.
    fn load_file(base_dir: &str, locale: &str) -> anyhow::Result<Translations> {
        let path = format!("{}/{}.toml", base_dir, locale);
        let content = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("i18n: cannot read {}: {}", path, e))?;
        let value: toml::Value = toml::from_str(&content)
            .map_err(|e| anyhow::anyhow!("i18n: cannot parse {}: {}", path, e))?;
        let mut flat = Translations::new();
        Self::flatten_value(&value, String::new(), &mut flat);
        Ok(flat)
    }

    /// Recursively flatten a TOML value into dot-separated keys.
    ///
    /// `{"nav": {"dashboard": "Dashboard"}}` → `"nav.dashboard" = "Dashboard"`
    fn flatten_value(value: &toml::Value, prefix: String, out: &mut Translations) {
        match value {
            toml::Value::Table(table) => {
                for (k, v) in table {
                    let new_prefix = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{}.{}", prefix, k)
                    };
                    Self::flatten_value(v, new_prefix, out);
                }
            }
            toml::Value::String(s) => {
                out.insert(prefix, s.clone());
            }
            other => {
                // Convert non-string leaves (booleans, integers, …) to strings
                out.insert(prefix, other.to_string());
            }
        }
    }

    // ------------------------------------------------------------------
    // Addon support
    // ------------------------------------------------------------------

    /// Register an additional locale directory (provided by an addon) and
    /// immediately reload all translations so the new strings are available.
    pub fn register_addon_locales(&self, addon_id: &str, locales_dir: String) {
        {
            let mut dirs = self
                .addon_locales_dirs
                .write()
                .unwrap_or_else(|e| e.into_inner());
            tracing::debug!(
                "i18n: registering addon '{}' locales at '{}'",
                addon_id,
                locales_dir
            );
            dirs.push(locales_dir);
        }
        self.reload();
    }

    // ------------------------------------------------------------------
    // Translation lookups
    // ------------------------------------------------------------------

    /// Look up a translation key for the given locale.
    ///
    /// Loaded locales already contain their fallback text (see [`reload`]);
    /// the default-locale lookup covers locale codes that were never loaded.
    /// The key itself is returned as a last resort.
    ///
    /// [`reload`]: Self::reload
    pub fn t(&self, locale: &str, key: &str) -> String {
        // 1. Requested locale
        if let Some(flat) = self.translations.get(locale)
            && let Some(v) = flat.get(key)
        {
            return v.clone();
        }

        // 2. Default locale fallback
        if locale != self.config.default
            && let Some(flat) = self.translations.get(&self.config.default)
            && let Some(v) = flat.get(key)
        {
            return v.clone();
        }

        // 3. Return the key itself so templates always render something
        key.to_string()
    }

    /// Look up a key and replace `{{var}}` placeholders with values from `vars`.
    pub fn t_with_vars(&self, locale: &str, key: &str, vars: &HashMap<String, String>) -> String {
        let mut text = self.t(locale, key);
        for (k, v) in vars {
            text = text.replace(&format!("{{{{{}}}}}", k), v);
        }
        text
    }

    /// Return the full translation map for a locale as a nested
    /// `serde_json::Value` object suitable for injection into template context.
    ///
    /// The flat `"nav.dashboard"` key is re-hydrated into
    /// `{"nav": {"dashboard": "…"}}`.
    pub fn get_translations_json(&self, locale: &str) -> serde_json::Value {
        let flat = self
            .translations
            .get(locale)
            .or_else(|| self.translations.get(&self.config.default));

        let mut root = serde_json::Map::new();
        if let Some(flat) = flat {
            for (dotted_key, value) in flat.iter() {
                Self::set_nested(
                    &mut root,
                    dotted_key,
                    serde_json::Value::String(value.clone()),
                );
            }
        }
        serde_json::Value::Object(root)
    }

    pub fn available_locales_json(&self) -> serde_json::Value {
        serde_json::to_value(self.available_locales()).unwrap_or(serde_json::Value::Array(vec![]))
    }

    /// Insert a value at a dot-separated path inside a JSON map.
    fn set_nested(
        map: &mut serde_json::Map<String, serde_json::Value>,
        key: &str,
        value: serde_json::Value,
    ) {
        let mut parts = key.splitn(2, '.');
        let head = match parts.next() {
            Some(h) => h,
            None => return,
        };

        if let Some(tail) = parts.next() {
            // Recurse into (or create) the nested object
            let child = map
                .entry(head.to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if let serde_json::Value::Object(ref mut m) = *child {
                Self::set_nested(m, tail, value);
            }
        } else {
            map.insert(head.to_string(), value);
        }
    }

    // ------------------------------------------------------------------
    // Accessors
    // ------------------------------------------------------------------

    pub fn available_locales(&self) -> &[LocaleInfo] {
        &self.config.available
    }

    /// Fingerprint of the map served for `locale`, falling back to the
    /// default locale the same way [`get_translations_json`] does.
    ///
    /// [`get_translations_json`]: Self::get_translations_json
    pub fn version(&self, locale: &str) -> String {
        self.versions
            .get(locale)
            .or_else(|| self.versions.get(&self.config.default))
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    pub fn default_locale(&self) -> &str {
        &self.config.default
    }
}

// ------------------------------------------------------------------
// Request-level locale detection
// ------------------------------------------------------------------

/// Detect the user's preferred locale from (in order of priority):
/// 1. A `locale` cookie
/// 2. The `Accept-Language` HTTP header
/// 3. The configured default
pub fn detect_locale(
    headers: &axum::http::HeaderMap,
    available: &[LocaleInfo],
    default: &str,
) -> String {
    // 1. Cookie takes highest priority
    if let Some(val) = get_cookie(headers, "locale")
        && is_available(&val, available)
    {
        return val;
    }

    // 2. Accept-Language header
    if let Some(accept) = headers.get(axum::http::header::ACCEPT_LANGUAGE)
        && let Ok(s) = accept.to_str()
    {
        // Parse "zh-CN,zh;q=0.9,en;q=0.8" style values
        let mut candidates: Vec<(&str, f32)> = s
            .split(',')
            .filter_map(|item| {
                let mut parts = item.trim().splitn(2, ';');
                let tag = parts.next()?.trim();
                let q: f32 = parts
                    .next()
                    .and_then(|p| p.trim().strip_prefix("q="))
                    .and_then(|q| q.parse().ok())
                    .unwrap_or(1.0);
                Some((tag, q))
            })
            .collect();
        candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for (tag, _) in candidates {
            // Match full tag first ("zh-CN"), then base language ("zh")
            if is_available(tag, available) {
                return tag.to_string();
            }
            let base = tag.split('-').next().unwrap_or(tag);
            if is_available(base, available) {
                return base.to_string();
            }
        }
    }

    // 3. Default
    default.to_string()
}

pub(crate) fn get_cookie(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    use axum::http::header::COOKIE;

    for cookie_header in headers.get_all(COOKIE) {
        if let Ok(s) = cookie_header.to_str() {
            let found = s.split(';').find_map(|pair| {
                let mut kv = pair.trim().splitn(2, '=');
                if kv.next().map(str::trim) == Some(name) {
                    Some(kv.next().unwrap_or("").trim().to_string())
                } else {
                    None
                }
            });
            if let Some(found) = found
                && !found.is_empty()
            {
                return Some(found);
            }
        }
    }
    None
}

fn is_available(code: &str, available: &[LocaleInfo]) -> bool {
    available.iter().any(|l| l.code == code)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    /// Build a minimal I18n with two in-memory locale files written to a tmpdir.
    fn make_i18n(tmp: &TempDir) -> I18n {
        let dir = tmp.path().join("locales");
        std::fs::create_dir_all(&dir).unwrap();

        // English
        let mut f = std::fs::File::create(dir.join("en.toml")).unwrap();
        writeln!(
            f,
            r#"
[common]
save = "Save"
cancel = "Cancel"

[messages]
saved = "{{{{name}}}} saved."
"#
        )
        .unwrap();

        // Chinese
        let mut f = std::fs::File::create(dir.join("zh.toml")).unwrap();
        writeln!(
            f,
            r#"
[common]
save = "保存"
"#
        )
        .unwrap();

        let config = LocaleConfig {
            default: "en".to_string(),
            available: vec![
                LocaleInfo {
                    code: "en".into(),
                    name: "English".into(),
                    native_name: "English".into(),
                },
                LocaleInfo {
                    code: "zh".into(),
                    name: "Chinese".into(),
                    native_name: "中文".into(),
                },
            ],
        };

        I18n::new_with_core_dir(config, dir.to_string_lossy().to_string())
    }

    #[test]
    fn lookup_existing_key() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        assert_eq!(i18n.t("en", "common.save"), "Save");
        assert_eq!(i18n.t("zh", "common.save"), "保存");
    }

    #[test]
    fn fallback_to_default_locale() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        // "common.cancel" is only in English
        assert_eq!(i18n.t("zh", "common.cancel"), "Cancel");
    }

    #[test]
    fn fallback_to_key_when_missing() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        assert_eq!(i18n.t("en", "nonexistent.key"), "nonexistent.key");
    }

    #[test]
    fn variable_interpolation() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        let mut vars = std::collections::HashMap::new();
        vars.insert("name".to_string(), "Extension 100".to_string());
        assert_eq!(
            i18n.t_with_vars("en", "messages.saved", &vars),
            "Extension 100 saved."
        );
    }

    #[test]
    fn get_translations_json_is_nested() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        let json = i18n.get_translations_json("en");
        let save = &json["common"]["save"];
        assert_eq!(save.as_str().unwrap(), "Save");
    }

    #[test]
    fn js_map_fills_missing_keys_from_default_locale() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        // "common.cancel" and "messages.saved" exist only in English.
        let json = i18n.get_translations_json("zh");
        assert_eq!(json["common"]["save"].as_str(), Some("保存"));
        assert_eq!(json["common"]["cancel"].as_str(), Some("Cancel"));
        assert_eq!(json["messages"]["saved"].as_str(), Some("{{name}} saved."));
    }

    #[test]
    fn addon_without_locale_file_falls_back_to_english() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        let addon_dir = tmp.path().join("addon_locales");
        std::fs::create_dir_all(&addon_dir).unwrap();
        std::fs::write(addon_dir.join("en.toml"), "[demo]\ntitle = \"Demo\"\n").unwrap();
        // The addon ships no zh.toml at all.
        i18n.register_addon_locales("demo", addon_dir.to_string_lossy().to_string());

        assert_eq!(i18n.t("zh", "demo.title"), "Demo");
        let json = i18n.get_translations_json("zh");
        assert_eq!(json["demo"]["title"].as_str(), Some("Demo"));
    }

    #[test]
    fn english_fills_gaps_even_when_not_offered() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("locales");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("en.toml"),
            "[common]\nsave = \"Save\"\ncancel = \"Cancel\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("de.toml"), "[common]\nsave = \"Speichern\"\n").unwrap();

        // German is the default and the only selectable locale.
        let config = LocaleConfig {
            default: "de".to_string(),
            available: vec![LocaleInfo {
                code: "de".into(),
                name: "German".into(),
                native_name: "Deutsch".into(),
            }],
        };
        let i18n = I18n::new_with_core_dir(config, dir.to_string_lossy().to_string());

        assert_eq!(i18n.t("de", "common.save"), "Speichern");
        assert_eq!(i18n.t("de", "common.cancel"), "Cancel");
        let json = i18n.get_translations_json("de");
        assert_eq!(json["common"]["cancel"].as_str(), Some("Cancel"));
        // English is only a fallback source, not an offered locale.
        assert_eq!(i18n.available_locales().len(), 1);
    }

    #[test]
    fn default_locale_wins_over_english_fallback() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("locales");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("en.toml"),
            "[common]\nok = \"OK\"\nhelp = \"Help\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("de.toml"), "[common]\nok = \"In Ordnung\"\n").unwrap();
        std::fs::write(dir.join("zh.toml"), "").unwrap();

        let config = LocaleConfig {
            default: "de".to_string(),
            available: ["de", "zh"]
                .iter()
                .map(|c| LocaleInfo {
                    code: (*c).into(),
                    name: (*c).into(),
                    native_name: (*c).into(),
                })
                .collect(),
        };
        let i18n = I18n::new_with_core_dir(config, dir.to_string_lossy().to_string());

        // zh lacks both keys: the default locale is tried first, English last.
        assert_eq!(i18n.t("zh", "common.ok"), "In Ordnung");
        assert_eq!(i18n.t("zh", "common.help"), "Help");
    }

    #[test]
    fn version_is_stable_and_changes_with_content() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        let en = i18n.version("en");
        assert_eq!(en.len(), 16);
        assert_ne!(en, i18n.version("zh"));

        // Same files, new instance: same fingerprint (browser cache stays valid).
        let again = make_i18n(&tmp);
        assert_eq!(again.version("en"), en);
        i18n.reload();
        assert_eq!(i18n.version("en"), en);

        // An addon adding keys changes the fingerprint.
        let addon_dir = tmp.path().join("addon_locales");
        std::fs::create_dir_all(&addon_dir).unwrap();
        std::fs::write(addon_dir.join("en.toml"), "[demo]\ntitle = \"Demo\"\n").unwrap();
        i18n.register_addon_locales("demo", addon_dir.to_string_lossy().to_string());
        assert_ne!(i18n.version("en"), en);
    }

    #[test]
    fn version_of_unknown_locale_is_the_default_one() {
        let tmp = TempDir::new().unwrap();
        let i18n = make_i18n(&tmp);
        assert_eq!(i18n.version("xx"), i18n.version("en"));
    }

    #[test]
    fn detect_locale_from_cookie() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            "locale=zh; rustpbx_session=abc".parse().unwrap(),
        );
        let available = vec![
            LocaleInfo {
                code: "en".into(),
                name: "English".into(),
                native_name: "English".into(),
            },
            LocaleInfo {
                code: "zh".into(),
                name: "Chinese".into(),
                native_name: "中文".into(),
            },
        ];
        assert_eq!(detect_locale(&headers, &available, "en"), "zh");
    }

    #[test]
    fn detect_locale_from_accept_language() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::ACCEPT_LANGUAGE,
            "zh-CN,zh;q=0.9,en;q=0.8".parse().unwrap(),
        );
        let available = vec![
            LocaleInfo {
                code: "en".into(),
                name: "English".into(),
                native_name: "English".into(),
            },
            LocaleInfo {
                code: "zh".into(),
                name: "Chinese".into(),
                native_name: "中文".into(),
            },
        ];
        assert_eq!(detect_locale(&headers, &available, "en"), "zh");
    }

    #[test]
    fn detect_locale_defaults_when_unsupported() {
        let headers = axum::http::HeaderMap::new();
        let available = vec![LocaleInfo {
            code: "en".into(),
            name: "English".into(),
            native_name: "English".into(),
        }];
        assert_eq!(detect_locale(&headers, &available, "en"), "en");
    }

    #[test]
    fn default_core_locales_dir_points_at_source_tree() {
        let dir = default_core_locales_dir();
        let path = std::path::Path::new(&dir);
        assert!(path.join("en.toml").is_file(), "missing en.toml under {}", dir);
        assert!(path.join("zh.toml").is_file(), "missing zh.toml under {}", dir);
    }

    #[test]
    fn all_template_t_keys_exist_in_en_and_zh_locales() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let core_dir = manifest_dir.join("locales");
        let addon_dirs = [
            manifest_dir.join("src/addons/acme/locales"),
            manifest_dir.join("src/addons/archive/locales"),
            manifest_dir.join("src/addons/queue/locales"),
            manifest_dir.join("src/addons/transcript/locales"),
        ];

        // 1. Every configured default locale's core TOML must parse cleanly.
        let console_cfg = crate::config::ConsoleConfig::default();
        let locale_cfg = LocaleConfig::from(&console_cfg);
        for info in &locale_cfg.available {
            I18n::load_file(&core_dir.to_string_lossy(), &info.code).unwrap_or_else(|e| {
                panic!("failed to load core locale '{}': {}", info.code, e);
            });
        }

        // 2. Load core + built-in addons into I18n so fallback & JSON hydration are exercised too.
        let i18n = I18n::new_with_core_dir(locale_cfg, core_dir.to_string_lossy().to_string());
        for (idx, dir) in addon_dirs.iter().enumerate() {
            i18n.register_addon_locales(&format!("addon_{}", idx), dir.to_string_lossy().to_string());
        }

        // 3. Collect raw keys from en and zh (core + addons) without fallback.
        let load_raw = |code: &str| -> Translations {
            let mut map = I18n::load_file(&core_dir.to_string_lossy(), code).unwrap();
            for dir in &addon_dirs {
                map.extend(I18n::load_file(&dir.to_string_lossy(), code).unwrap());
            }
            map
        };
        let en = load_raw("en");
        let zh = load_raw("zh");

        // 4. Every quoted string passed to `| t` or `| tvars` in any template must exist in en & zh.
        let re = regex::Regex::new(r#"(?s)(?:"([^"]+)"|'([^']+)')\s*\|\s*t(?:vars)?\b"#).unwrap();
        let mut html_files = Vec::new();
        let mut stack = vec![manifest_dir.join("templates"), manifest_dir.join("src/addons")];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().and_then(|s| s.to_str()) == Some("html") {
                        html_files.push(p);
                    }
                }
            }
        }
        assert!(!html_files.is_empty(), "expected console HTML templates");

        let mut missing = Vec::new();
        for path in html_files {
            let content = std::fs::read_to_string(&path).unwrap();
            for cap in re.captures_iter(&content) {
                let key = cap.get(1).or_else(|| cap.get(2)).unwrap().as_str();
                if !en.contains_key(key) || !zh.contains_key(key) {
                    missing.push(format!(
                        "{}: {:?} (en={}, zh={})",
                        path.strip_prefix(manifest_dir).unwrap_or(&path).display(),
                        key,
                        en.contains_key(key),
                        zh.contains_key(key)
                    ));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "template `| t` keys missing from en/zh locales:\n{}",
            missing.join("\n")
        );

        // 5. Spot-check JS-consumed keys resolve in both en and zh JSON maps.
        for code in ["en", "zh", "de", "ja", "ar"] {
            let json = i18n.get_translations_json(code);
            assert!(json["errors"]["network"].as_str().is_some(), "missing errors.network in {}", code);
            assert!(
                json["call_record"]["filter_outbound_sip_trunks"].as_str().is_some(),
                "missing call_record.filter_outbound_sip_trunks in {}",
                code
            );
            assert!(json["common"]["active"].as_str().is_some(), "missing common.active in {}", code);
            assert!(json["common"]["system"].as_str().is_some(), "missing common.system in {}", code);
        }
    }
}
