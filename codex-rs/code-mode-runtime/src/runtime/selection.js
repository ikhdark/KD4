// Native reader vocabulary is separate from promise settlement. A successful
// status alone need not mean the selector delivered its complete payload.
const {ReadMode, PathStatus, ToolOutputSelectorStatus: SelectorStatus} = statuses;
// Shared with graph acceptance, which must scan every row of a full batch.
const readFilePathLimit = statuses.ReadFilePathLimit;
const selectorComplete = row => row.status === SelectorStatus.Ok && row.complete === true;
const selectorOmitted = status => status === SelectorStatus.SelectorTooLarge || status === SelectorStatus.AggregateOmitted;
