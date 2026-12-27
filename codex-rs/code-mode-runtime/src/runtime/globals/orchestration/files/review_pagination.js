// Render the verified snapshot pair in native order, never the clipped preview.
const ReviewView = Object.freeze({Context:"context", Changes:"changes"});
const reviewRecovery = "; inspect original rows and review.readbacks";
const moreReviewPages = "Use const {pages} = review_patch.pages(file,{remaining:true}); show these pages in order.";
const missingReviewBody = "missing edit body" + reviewRecovery;

function orderedReviewSections(file, view) {
  if (view?.complete) return view.sections;
  if (!Array.isArray(view?.remaining)) {
    if (file.complete) return file.sections;
    throw new Error("missing edit headers" + reviewRecovery);
  }
  const rest = view.remaining;
  let next = 0;
  const result = view.sections.map(section => {
    if (section.text_included) return section;
    const body = rest[next++];
    if (!body || body.before.start !== section.before.start || body.after.start !== section.after.start ||
        body.before.count !== section.before.count || body.after.count !== section.after.count)
      throw new Error("mismatched edit overflow" + reviewRecovery);
    return {...body, text_included:true};
  });
  if (rest.length - next !== view.omitted)
    throw new Error("incomplete edit overflow" + reviewRecovery);
  for (; next < rest.length; next++) result.push({...rest[next], text_included:true});
  return result;
}

function* reviewPages(sections, reviewBudget, firstOnly = false, skip = 0) {
  const coord = side => (side.count ? side.start : side.start - 1) + "," + side.count;
  let page = "", budget = reviewBudget(), count = 0;
  // Looking one unit past the first page preserves every split decision
  // without formatting a whole multi-megabyte hunk for its first lines.
  const limit = firstOnly ? budget.remaining + 1 : undefined;
  const noNewline = "\n\\ No newline at end of file\n";
  const take = text => {
    const part = text.slice(skip);
    skip = Math.max(0, skip - text.length);
    return part;
  };
  const body = (sign, text) => {
    if (!text) return "";
    const part = text.slice(0, limit);
    const marker = part.endsWith("\n") ? "" : noNewline;
    // Advance in the signed diff coordinate space without constructing any
    // previously shown line bodies. A page can end in the middle of a line.
    let start = 0;
    while (skip && start < part.length) {
      const lf = part.indexOf("\n", start);
      const end = lf < 0 ? part.length : lf + 1;
      const width = 1 + end - start;
      if (skip < width) break;
      skip -= width;
      start = end;
    }
    if (start === part.length) return take(marker);
    const prefix = skip === 0 ? sign : "";
    const tail = part.slice(start + Math.max(0, skip - 1));
    skip = 0;
    return prefix + tail.replace(/\n(?!$)/g, "\n" + sign) + marker;
  };
  for (const {before, after} of sections) {
    if (typeof before.text !== "string" || typeof after.text !== "string")
      throw new Error(missingReviewBody);
    const hunk = take("@@ -" + coord(before) + " +" + coord(after) + " @@\n") +
      body("-", before.text) + body("+", after.text);
    if (!hunk) continue;
    if (page && (count === budget.sections || hunk.length > budget.remaining)) {
      yield {page, count, more:true};
      if (firstOnly) return;
      page = ""; budget = reviewBudget(); count = 0;
    }
    for (let start = 0; start < hunk.length;) {
      let end = Math.min(start + budget.remaining, hunk.length);
      if (end < hunk.length) {
        // Prefer whole lines. Do not split CRLF or a surrogate pair.
        const lf = start + hunk.slice(start, end).lastIndexOf("\n");
        if (lf >= start) end = lf + 1;
        else if (/[\uD800-\uDBFF\r]/.test(hunk[end - 1])) end--;
      }
      page += hunk.slice(start, end);
      budget.remaining -= end - start;
      start = end;
      if (end < hunk.length) {
        yield {page, count:count + 1, more:true};
        if (firstOnly) return;
        page = ""; budget = reviewBudget(); count = 0;
      }
    }
    count++;
  }
  if (skip) throw new Error("invalid review page continuation" + reviewRecovery);
  if (page) yield {page, count, more:false};
}

function startReviewPages(file, changed, allowance, reviewBudget) {
  // Keep the same page boundaries as explicit retrieval. A partial page
  // would force callers to splice text or replay already displayed edits.
  let next = 0;
  if (allowance.sections && allowance.remaining) {
    const sections = orderedReviewSections(file, changed);
    const {page, count, more} = reviewPages(sections, reviewBudget, true).next().value;
    if (count <= allowance.sections && page.length <= allowance.remaining) {
      allowance.sections -= count;
      allowance.remaining -= page.length;
      file.change_page_0 = page;
      if (!more) return;
      next++;
    }
  }
  file.next_page = next;
  // next_page counts from 0, so a truth test on it skips a first page that was not shown.
  file.has_more = true;
  file.recovery = moreReviewPages;
}

function installReviewPagination(reviewBudget) {
  Object.defineProperty(review_patch, "sections", {
    value: function sections(file) {
      return orderedReviewSections(file, file.changed);
    },
  });

  Object.defineProperty(review_patch, "pages", {
    value: function pages(file, {preferred = false, remaining = false} = {}) {
      if (typeof remaining !== "boolean" || (remaining && preferred))
        throw new TypeError("review_patch.pages remaining must be boolean and cannot be combined with preferred");
      const context = preferred && file.preferred_view === ReviewView.Context && file.complete;
      const sections = context ? file.sections : review_patch.sections(file);
      const view = !context && (file.changed?.complete || file.changed?.remaining)
        ? ReviewView.Changes : ReviewView.Context;
      if (remaining && file.next_page === undefined) return {view, pages:[]};
      // next_page is 0 or 1. Reuse the emitted prefix length, including for
      // older stored reviews, without creating a second page-zero string.
      const skip = remaining && file.next_page === 1 ? file.change_page_0?.length : 0;
      if (remaining && (file.next_page !== (skip ? 1 : 0) ||
          (skip && typeof file.change_page_0 !== "string")))
        throw new Error("invalid review page continuation" + reviewRecovery);
      return {view, pages:Array.from(reviewPages(sections, reviewBudget, false, skip), part => part.page)};
    },
  });
}
