use crate::StreamTextChunk;
use crate::StreamTextParser;
use crate::tagged_line_parser::TagSpec;
use crate::tagged_line_parser::TaggedLineParser;
use crate::tagged_line_parser::TaggedLineSegment;

const OPEN_TAG: &str = "<proposed_plan>";
const CLOSE_TAG: &str = "</proposed_plan>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanTag {
    ProposedPlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposedPlanSegment {
    Normal(String),
    ProposedPlanStart,
    ProposedPlanDelta(String),
    /// A standalone closing tag ended the block.
    ProposedPlanEnd,
    /// The stream ended while the block was still open.
    ProposedPlanUnterminated,
}

/// Parser for `<proposed_plan>` blocks emitted in plan mode.
///
/// Tag-only lines inside backtick or tilde code fences are literal text. Fence
/// lines allow up to three leading spaces; code-fence containers are not parsed.
/// LF, CRLF, and CR delimit lines. Tag lines, including padding but excluding
/// the line ending, may be at most 8 KiB; longer lines are treated as literal text.
///
/// Implements [`StreamTextParser`] so callers can consume:
/// - `visible_text`: normal assistant text with plan blocks removed
/// - `extracted`: ordered plan segments (includes `Normal(...)` segments for ordering fidelity)
#[derive(Debug)]
pub struct ProposedPlanParser {
    parser: TaggedLineParser<PlanTag>,
}

impl ProposedPlanParser {
    pub fn new() -> Self {
        Self {
            parser: TaggedLineParser::new(vec![TagSpec {
                open: OPEN_TAG,
                close: CLOSE_TAG,
                tag: PlanTag::ProposedPlan,
            }]),
        }
    }
}

impl Default for ProposedPlanParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamTextParser for ProposedPlanParser {
    type Extracted = ProposedPlanSegment;

    fn push_str(&mut self, chunk: &str) -> StreamTextChunk<Self::Extracted> {
        let mut out = StreamTextChunk::default();
        self.parser
            .parse(chunk, |segment| append_segment(&mut out, segment));
        out
    }

    fn finish(&mut self) -> StreamTextChunk<Self::Extracted> {
        let mut out = StreamTextChunk::default();
        self.parser.finish(|segment| append_segment(&mut out, segment));
        out
    }
}

fn append_segment(
    out: &mut StreamTextChunk<ProposedPlanSegment>,
    segment: TaggedLineSegment<'_, PlanTag>,
) {
    let mapped = match segment {
        TaggedLineSegment::Normal(text) => {
            out.visible_text.push_str(text);
            if let Some(ProposedPlanSegment::Normal(existing)) = out.extracted.last_mut() {
                existing.push_str(text);
                return;
            }
            ProposedPlanSegment::Normal(text.to_owned())
        }
        TaggedLineSegment::TagStart(PlanTag::ProposedPlan) => ProposedPlanSegment::ProposedPlanStart,
        TaggedLineSegment::TagDelta(PlanTag::ProposedPlan, text) => {
            if let Some(ProposedPlanSegment::ProposedPlanDelta(existing)) = out.extracted.last_mut() {
                existing.push_str(text);
                return;
            }
            ProposedPlanSegment::ProposedPlanDelta(text.to_owned())
        }
        TaggedLineSegment::TagEnd(PlanTag::ProposedPlan) => ProposedPlanSegment::ProposedPlanEnd,
        TaggedLineSegment::TagUnterminated(PlanTag::ProposedPlan) => {
            ProposedPlanSegment::ProposedPlanUnterminated
        }
    };
    out.extracted.push(mapped);
}

/// Returns visible text, excluding the contents of completed and unterminated plan blocks.
pub fn strip_proposed_plan_blocks(text: &str) -> String {
    let mut parser = ProposedPlanParser::new();
    let mut visible = String::new();
    let mut emit = |segment: TaggedLineSegment<'_, PlanTag>| {
        if let TaggedLineSegment::Normal(text) = segment {
            visible.push_str(text);
        }
    };
    parser.parser.parse(text, &mut emit);
    parser.parser.finish(emit);
    visible
}

/// Returns the contents of the last explicitly closed proposed-plan block.
/// An unterminated block is streamed but does not replace a completed plan.
pub fn extract_proposed_plan_text(text: &str) -> Option<String> {
    let mut parser = ProposedPlanParser::new();
    let mut current = String::new();
    let mut completed = None;
    let mut emit = |segment: TaggedLineSegment<'_, PlanTag>| match segment {
        TaggedLineSegment::TagDelta(PlanTag::ProposedPlan, text) => current.push_str(text),
        TaggedLineSegment::TagEnd(PlanTag::ProposedPlan) => {
            std::mem::swap(&mut current, completed.get_or_insert_with(String::new));
            current.clear();
        }
        _ => {}
    };
    parser.parser.parse(text, &mut emit);
    parser.parser.finish(emit);
    completed
}

