use std::collections::HashSet;
use tiktoken_rs::{ChatCompletionRequestMessage, CoreBPE, EncodeError};
use tiktoken_rs::tokenizer::Tokenizer;

fn encoder(name: &str) -> anyhow::Result<&'static CoreBPE> {
    Ok(match name {
        "p50k" => tiktoken_rs::bpe_for_tokenizer(Tokenizer::P50kBase)?,
        "p50k-edit" => tiktoken_rs::bpe_for_tokenizer(Tokenizer::P50kEdit)?,
        "cl100k" => tiktoken_rs::cl100k_base_singleton(),
        "o200k" => tiktoken_rs::o200k_base_singleton(),
        _ => tiktoken_rs::bpe_for_model(name)?,
    })
}

fn show<T: std::fmt::Debug>(name: &str, result: anyhow::Result<T>) {
    match result {
        Ok(value) => println!("{name}: {value:?}"),
        Err(error) => println!(
            "{name}: {error}; regex={:?}; diagnostic={:?}; utf8={:?}; cause={:?}",
            error.downcast_ref::<fancy_regex::Error>(),
            error.downcast_ref::<EncodeError>(),
            error.downcast_ref::<std::string::FromUtf8Error>(),
            error.source(),
        ),
    }
}

fn main() -> anyhow::Result<()> {
    let input = std::fs::read_to_string(std::env::args().nth(1).unwrap())?;
    for row in input.lines() {
        let fields: Vec<_> = row.split('\t').collect();
        println!("{row}");
        match fields.as_slice() {
            ["unstable", model, prefix, suffix] => {
                let bpe = encoder(model)?;
                let allowed = HashSet::new();
                let (stable, completions) = bpe.try_encode_unstable(prefix, &allowed)?;
                let ordinary = bpe.try_encode_ordinary(&format!("{prefix}{suffix}"))?;
                let prefix_tokens = bpe.try_encode_ordinary(prefix)?;
                println!("  stable={stable:?}; ordinary(prefix)={prefix_tokens:?}; ordinary(full)={ordinary:?}");
                println!("  candidate for full suffix: {:?}", ordinary.strip_prefix(stable.as_slice()).and_then(|tail| completions.get(tail)));
            }
            ["custom", pattern, text, missing] => {
                let encoder = (0..=255).filter(|byte| !missing.as_bytes().contains(byte))
                    .map(|byte| (vec![byte], u32::from(byte))).collect();
                let bpe = CoreBPE::new(encoder, [("<|s|>".into(), 256)].into_iter().collect(), pattern)?;
                let allowed = HashSet::from(["<|s|>"]);
                show("  count", bpe.count(text, &allowed));
                show("  encode_as", bpe.encode_as::<u64>(text, &allowed));
                show("  split", bpe.split_by_token_bytes(text, true).map(|tokens| tokens.collect::<Vec<_>>()));
                println!("  legacy typed encode: {:?}", bpe.encode(text, &allowed));
            }
            ["decode", model, rank] => {
                let bpe = encoder(model)?;
                let rank = rank.parse()?;
                println!("  bytes: {:?}", bpe.decode_bytes(&[rank]));
                show("  decode", bpe.decode(&[rank]));
            }
            ["budget", model, content, repetitions] => {
                let message = ChatCompletionRequestMessage {
                    role: "user".into(),
                    content: Some(content.repeat(repetitions.parse()?)),
                    ..Default::default()
                };
                println!("  limits: {:?}", tiktoken_rs::model::get_model_limits(model));
                show("  output estimate", tiktoken_rs::get_chat_completion_max_tokens(model, &[message]));
            }
            _ => anyhow::bail!("unknown operation: {row}"),
        }
    }
    Ok(())
}
