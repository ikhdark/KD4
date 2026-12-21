use rustc_lexer::FrontmatterAllowed;
use rustc_lexer::TokenKind;
use rustc_lexer::is_ident;
use rustc_lexer::tokenize;

pub fn parse_argument_comment(text: &str) -> Option<&str> {
    let trimmed = text.trim_end();
    if !trimmed.ends_with("*/") {
        return None;
    }
    let (start, end) = block_comment_ranges(trimmed).last()?;
    if end != trimmed.len() {
        return None;
    }
    argument_comment_name(trimmed, start, end)
}

pub fn argument_comment_ranges(source: &str) -> Vec<(usize, usize)> {
    block_comment_ranges(source)
        .filter(|&(start, end)| argument_comment_name(source, start, end).is_some())
        .collect()
}

fn argument_comment_name(source: &str, start: usize, end: usize) -> Option<&str> {
    let name = &source[start + 2..end - 2];
    is_ident(name).then_some(name)
}

fn block_comment_ranges(source: &str) -> impl Iterator<Item = (usize, usize)> {
    let mut offset = 0;
    tokenize(source, FrontmatterAllowed::No).filter_map(move |token| {
        let start = offset;
        offset += token.len as usize;
        matches!(
            token.kind,
            TokenKind::BlockComment { doc_style: None, terminated: true }
        )
        .then_some((start, offset))
    })
}

pub fn parse_argument_comment_prefix(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let comment = trimmed.strip_prefix("/*")?;
    let (name, _) = comment.split_once("*/")?;
    is_ident(name).then_some(name)
}
