// Self-contained fixtures also used by language detection tests.
#![cfg(feature = "default_tokenizer")]

pub const ENGLISH_TEXTS: &[&str] = &[
    "The cats are sleeping in the garden, while the dogs are running to the house.",
    "Slice the apples, cook them gently, and wait until they are soft.",
];

pub const GERMAN_TEXTS: &[&str] = &[
    "Die Katzen schlafen im Garten und die Hunde laufen zum Haus.",
    "Wir wollen die Äpfel langsam kochen, bis sie weich sind.",
];
