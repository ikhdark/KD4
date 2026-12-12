use rust_stemmers::{Algorithm as StemmingAlgorithm, Stemmer};
use std::{
    borrow::Cow,
    collections::HashSet,
    fmt::{self, Debug},
    sync::OnceLock,
};
use stop_words::LANGUAGE as StopWordLanguage;
use unicode_segmentation::UnicodeSegmentation;
#[cfg(feature = "language_detection")]
use whichlang::Lang as DetectedLanguage;

use crate::tokenizer::Tokenizer;

/// Languages supported by the tokenizer.
#[allow(missing_docs)]
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum Language {
    Arabic,
    Danish,
    Dutch,
    English,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
}

/// The language mode used by the tokenizer. This determines the algorithm used for stemming and
/// the dictionary of stopwords. This enum is non-exhaustive as the `Detect` variant is only
/// available when the `language_detection` feature is enabled.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum LanguageMode {
    /// Detect each input independently. Use a fixed language when the corpus language is known.
    ///
    /// Detection selects Arabic, Dutch, English, French, German, Italian, Portuguese, Russian,
    /// Spanish, Swedish, or Turkish. Other detections use language-independent tokenization.
    #[cfg(feature = "language_detection")]
    Detect,
    /// Use a fixed language.
    Fixed(Language),
}

impl Default for LanguageMode {
    fn default() -> Self {
        LanguageMode::Fixed(Language::English)
    }
}

impl From<Language> for LanguageMode {
    fn from(language: Language) -> Self {
        LanguageMode::Fixed(language)
    }
}

#[cfg(feature = "language_detection")]
impl TryFrom<DetectedLanguage> for Language {
    type Error = ();

    fn try_from(detected_language: DetectedLanguage) -> Result<Self, Self::Error> {
        match detected_language {
            DetectedLanguage::Ara => Ok(Language::Arabic),
            DetectedLanguage::Cmn => Err(()),
            DetectedLanguage::Deu => Ok(Language::German),
            DetectedLanguage::Eng => Ok(Language::English),
            DetectedLanguage::Fra => Ok(Language::French),
            DetectedLanguage::Hin => Err(()),
            DetectedLanguage::Ita => Ok(Language::Italian),
            DetectedLanguage::Jpn => Err(()),
            DetectedLanguage::Kor => Err(()),
            DetectedLanguage::Nld => Ok(Language::Dutch),
            DetectedLanguage::Por => Ok(Language::Portuguese),
            DetectedLanguage::Rus => Ok(Language::Russian),
            DetectedLanguage::Spa => Ok(Language::Spanish),
            DetectedLanguage::Swe => Ok(Language::Swedish),
            DetectedLanguage::Tur => Ok(Language::Turkish),
            DetectedLanguage::Vie => Err(()),
        }
    }
}

impl From<&Language> for StemmingAlgorithm {
    fn from(language: &Language) -> Self {
        match language {
            Language::Arabic => StemmingAlgorithm::Arabic,
            Language::Danish => StemmingAlgorithm::Danish,
            Language::Dutch => StemmingAlgorithm::Dutch,
            Language::English => StemmingAlgorithm::English,
            Language::French => StemmingAlgorithm::French,
            Language::German => StemmingAlgorithm::German,
            Language::Greek => StemmingAlgorithm::Greek,
            Language::Hungarian => StemmingAlgorithm::Hungarian,
            Language::Italian => StemmingAlgorithm::Italian,
            Language::Norwegian => StemmingAlgorithm::Norwegian,
            Language::Portuguese => StemmingAlgorithm::Portuguese,
            Language::Romanian => StemmingAlgorithm::Romanian,
            Language::Russian => StemmingAlgorithm::Russian,
            Language::Spanish => StemmingAlgorithm::Spanish,
            Language::Swedish => StemmingAlgorithm::Swedish,
            Language::Tamil => StemmingAlgorithm::Tamil,
            Language::Turkish => StemmingAlgorithm::Turkish,
        }
    }
}

impl TryFrom<&Language> for StopWordLanguage {
    type Error = ();

    fn try_from(language: &Language) -> Result<Self, Self::Error> {
        match language {
            Language::Arabic => Ok(StopWordLanguage::Arabic),
            Language::Danish => Ok(StopWordLanguage::Danish),
            Language::Dutch => Ok(StopWordLanguage::Dutch),
            Language::English => Ok(StopWordLanguage::English),
            Language::French => Ok(StopWordLanguage::French),
            Language::German => Ok(StopWordLanguage::German),
            Language::Greek => Ok(StopWordLanguage::Greek),
            Language::Hungarian => Ok(StopWordLanguage::Hungarian),
            Language::Italian => Ok(StopWordLanguage::Italian),
            Language::Norwegian => Ok(StopWordLanguage::Norwegian),
            Language::Portuguese => Ok(StopWordLanguage::Portuguese),
            Language::Romanian => Ok(StopWordLanguage::Romanian),
            Language::Russian => Ok(StopWordLanguage::Russian),
            Language::Spanish => Ok(StopWordLanguage::Spanish),
            Language::Swedish => Ok(StopWordLanguage::Swedish),
            Language::Tamil => Err(()),
            Language::Turkish => Ok(StopWordLanguage::Turkish),
        }
    }
}

fn normalize(text: &str) -> Cow<'_, str> {
    deunicode::deunicode_with_tofu_cow(text, "[?]")
}

fn lowercase(text: &str, turkish: bool) -> String {
    if !turkish || !text.contains(['I', 'İ']) {
        return text.to_lowercase();
    }

    let mut mapped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            'I' if chars.peek() == Some(&'\u{307}') => {
                // The decomposed representation of dotted capital İ.
                chars.next();
                mapped.push('i');
            }
            'I' => mapped.push('ı'),
            'İ' => mapped.push('i'),
            _ => mapped.push(ch),
        }
    }
    mapped.to_lowercase()
}

fn single_word(text: &str) -> Option<&str> {
    let mut words = text.unicode_words();
    let word = words.next()?;
    words.next().is_none().then_some(word)
}

fn get_stopwords(language: &Language, normalized: bool) -> Option<&'static HashSet<String>> {
    let stopword_language = StopWordLanguage::try_from(language).ok()?;
    const LANGUAGES: usize = Language::Turkish as usize + 1;
    static STOPWORDS: [[OnceLock<HashSet<String>>; 2]; LANGUAGES] =
        [const { [const { OnceLock::new() }; 2] }; LANGUAGES];

    let slot = &STOPWORDS[language.clone() as usize][usize::from(normalized)];
    Some(slot.get_or_init(|| {
        let turkish = !normalized && *language == Language::Turkish;
        stop_words::get(stopword_language)
            .iter()
            .filter_map(|entry| {
                let entry = if normalized {
                    normalize(entry)
                } else {
                    Cow::Borrowed(*entry)
                };
                let entry = lowercase(&entry, turkish);
                // A phrase must not become multiple independent stopwords.
                single_word(&entry).map(str::to_owned)
            })
            .collect()
    }))
}

fn native_script(language: &Language) -> Option<fn(char) -> bool> {
    match language {
        Language::Arabic => Some(|ch| {
            matches!(
                ch,
                '\u{0600}'..='\u{06ff}' | '\u{0750}'..='\u{077f}' | '\u{08a0}'..='\u{08ff}'
                    | '\u{fb50}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}'
            )
        }),
        Language::Greek => {
            Some(|ch| matches!(ch, '\u{0370}'..='\u{03ff}' | '\u{1f00}'..='\u{1fff}'))
        }
        Language::Russian => Some(|ch| matches!(ch, '\u{0400}'..='\u{052f}')),
        Language::Tamil => Some(|ch| matches!(ch, '\u{0b80}'..='\u{0bff}')),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct Settings {
    stemming: bool,
    stopwords: bool,
    normalization: bool,
}

impl Settings {
    fn new(stemming: bool, stopwords: bool, normalization: bool) -> Self {
        Settings {
            stemming,
            stopwords,
            normalization,
        }
    }
}

struct Components {
    settings: Settings,
    turkish_case: bool,
    native_script: Option<fn(char) -> bool>,
    stemmer: Option<Stemmer>,
    stopwords: Option<&'static HashSet<String>>,
}

impl Components {
    fn new(settings: Settings, language: Option<&Language>) -> Self {
        let stemmer = language
            .filter(|_| settings.stemming)
            .map(|lang| Stemmer::create(lang.into()));
        let stopwords = language
            .filter(|_| settings.stopwords)
            .and_then(|lang| get_stopwords(lang, settings.normalization));
        Self {
            turkish_case: !settings.normalization && language == Some(&Language::Turkish),
            native_script: language
                .filter(|_| settings.normalization && stemmer.is_some())
                .and_then(native_script),
            settings,
            stemmer,
            stopwords,
        }
    }

    fn is_stopword(&self, word: &str) -> bool {
        self.stopwords.is_some_and(|words| words.contains(word))
    }

    fn append_tokens(&self, input: &str, tokens: &mut Vec<String>) {
        let text = if self.settings.normalization {
            normalize(input)
        } else {
            Cow::Borrowed(input)
        };
        let text = lowercase(&text, self.turkish_case);
        tokens.extend(
            text.unicode_words()
                .filter(|word| !self.is_stopword(word))
                .map(|word| match &self.stemmer {
                    Some(stemmer) => stemmer.stem(word).into_owned(),
                    None => word.to_owned(),
                }),
        );
    }

    fn tokenize(&self, input: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        if let (Some(stemmer), Some(is_native)) = (&self.stemmer, self.native_script) {
            let mut plain_start = 0;
            // Keep non-word gaps (e.g. emoji) in the ordinary normalization pipeline.
            for (start, word) in input
                .unicode_word_indices()
                .filter(|(_, word)| word.chars().any(is_native))
            {
                self.append_tokens(&input[plain_start..start], &mut tokens);
                plain_start = start + word.len();

                let normalized = normalize(word).to_lowercase();
                if single_word(&normalized).is_some_and(|word| self.is_stopword(word)) {
                    continue;
                }

                // Match native suffixes before transliteration destroys the script.
                let lower = word.to_lowercase();
                let stem = stemmer.stem(&lower);
                let output = if stem == lower {
                    normalized
                } else {
                    normalize(&stem).to_lowercase()
                };
                tokens.extend(output.unicode_words().map(str::to_owned));
            }
            self.append_tokens(&input[plain_start..], &mut tokens);
        } else {
            self.append_tokens(input, &mut tokens);
        }
        tokens
    }
}

#[non_exhaustive]
enum Resources {
    Static(Components),
    #[cfg(feature = "language_detection")]
    Dynamic(Settings),
}

pub struct DefaultTokenizer {
    resources: Resources,
}

impl Debug for DefaultTokenizer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let settings = match &self.resources {
            Resources::Static(components) => components.settings.clone(),
            #[cfg(feature = "language_detection")]
            Resources::Dynamic(settings) => settings.clone(),
        };
        write!(f, "DefaultTokenizer({settings:?})")
    }
}

impl DefaultTokenizer {
    /// Creates a new `DefaultTokenizer` with the given `LanguageMode`.
    pub fn new(language_mode: impl Into<LanguageMode>) -> DefaultTokenizer {
        Self::builder().language_mode(language_mode).build()
    }

    /// Creates a new `DefaultTokenizerBuilder` that you can use to customise the tokenizer.
    pub fn builder() -> DefaultTokenizerBuilder {
        DefaultTokenizerBuilder::new()
    }

    fn _new(
        language_mode: impl Into<LanguageMode>,
        normalization: bool,
        stemming: bool,
        stopwords: bool,
    ) -> DefaultTokenizer {
        let language_mode = &language_mode.into();
        let settings = Settings::new(stemming, stopwords, normalization);
        let resources = match language_mode {
            #[cfg(feature = "language_detection")]
            LanguageMode::Detect if normalization && !settings.stemming && !settings.stopwords => {
                Resources::Static(Components::new(settings, None))
            }
            #[cfg(feature = "language_detection")]
            LanguageMode::Detect => Resources::Dynamic(settings),
            LanguageMode::Fixed(lang) => Resources::Static(Components::new(settings, Some(lang))),
        };
        DefaultTokenizer { resources }
    }

    #[cfg(feature = "language_detection")]
    fn detect_language(text: &str) -> Option<Language> {
        Language::try_from(whichlang::detect_language(text)).ok()
    }

    fn tokenize(&self, input_text: &str) -> Vec<String> {
        if input_text.is_empty() {
            return Vec::new();
        }
        match &self.resources {
            Resources::Static(components) => components.tokenize(input_text),
            #[cfg(feature = "language_detection")]
            Resources::Dynamic(settings) => {
                let detected_language = Self::detect_language(input_text);
                let components = Components::new(settings.clone(), detected_language.as_ref());
                components.tokenize(input_text)
            }
        }
    }
}

impl Tokenizer for DefaultTokenizer {
    fn tokenize(&self, input_text: &str) -> Vec<String> {
        DefaultTokenizer::tokenize(self, input_text)
    }
}

impl Default for DefaultTokenizer {
    fn default() -> Self {
        DefaultTokenizer::new(LanguageMode::default())
    }
}

/// Configures language handling, normalization, stopwords, and stemming.
pub struct DefaultTokenizerBuilder {
    language_mode: LanguageMode,
    normalization: bool,
    stemming: bool,
    stopwords: bool,
}

impl Default for DefaultTokenizerBuilder {
    fn default() -> Self {
        DefaultTokenizerBuilder::new()
    }
}

impl DefaultTokenizerBuilder {
    /// Creates a new `DefaultTokenizerBuilder`.
    pub fn new() -> DefaultTokenizerBuilder {
        DefaultTokenizerBuilder {
            language_mode: LanguageMode::default(),
            normalization: true,
            stemming: true,
            stopwords: true,
        }
    }

    /// Sets the language mode used by the tokenizer. Default is `Language::English`.
    pub fn language_mode(mut self, language_mode: impl Into<LanguageMode>) -> Self {
        self.language_mode = language_mode.into();
        self
    }

    /// Enables or disables normalization. Normalization converts unicode characters to ASCII.
    /// (With normalization, 'é' -> 'e', '🍕' -> 'pizza', etc.)
    /// Stemmers for Arabic, Greek, Russian and Tamil analyze native words before this conversion.
    /// Default is `true`.
    pub fn normalization(mut self, normalization: bool) -> Self {
        self.normalization = normalization;
        self
    }

    /// Enables or disables stemming. Stemming reduces words to their root form.
    /// (With stemming, 'running' -> 'run', 'connection' -> 'connect', etc.)
    /// Default is `true`.
    pub fn stemming(mut self, stemming: bool) -> Self {
        self.stemming = stemming;
        self
    }

    /// Enables or disables stopwords. Stopwords are common words that carry little meaning.
    /// (With stopwords, 'the', 'and', 'is', etc. are removed.)
    /// Tamil has a stemmer but no supplied stopword dictionary.
    /// Default is `true`.
    pub fn stopwords(mut self, stopwords: bool) -> Self {
        self.stopwords = stopwords;
        self
    }

    /// Builds the `DefaultTokenizer`.
    pub fn build(self) -> DefaultTokenizer {
        DefaultTokenizer::_new(
            self.language_mode,
            self.normalization,
            self.stemming,
            self.stopwords,
        )
    }
}
