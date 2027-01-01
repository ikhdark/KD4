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

// Bind the ordered native coordinates and exact bodies to both verified endpoints.
// Hash the sides separately: the joined diff (including prefixes) can exceed
// the single-string byte limit even when each verified snapshot fits.
function reviewIdentity(file, changed, sections = orderedReviewSections(file, changed)) {
  const side = ({start, count, text}) => {
    const hash = typeof text === "string" && text.isWellFormed() && snapshotBytes(text);
    if (!hash) throw new Error(missingReviewBody);
    return [start, count, hash];
  };
  return snapshotBytes(JSON.stringify([file.path, file.move_path, file.kind,
    file.before_sha256, file.readback_sha256, reviewPageView(changed),
    sections.map(({before, after}) => [side(before), side(after)])]));
}

function reviewPageView(changed) {
  return changed?.complete || changed?.remaining ? ReviewView.Changes : ReviewView.Context;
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

  // A caller can check a prefix or an entire rendering. Count only an
  // uninterrupted sequence starting at page zero, never how much was seen.
  Object.defineProperty(review_patch, "coverage", {
    value: function coverage(file, pages = []) {
      if (!Array.isArray(pages)) throw new TypeError("review_patch.coverage expects an array of pages");
      const changed = file.changed;
      if (!file.changes_recoverable || !changed?.coverage_sha256)
        return {complete:false, reason:"no verified page identity" + reviewRecovery};
      const sections = orderedReviewSections(file, changed);
      if (reviewIdentity(file, changed, sections) !== changed.coverage_sha256)
        throw new Error("review sections or endpoint identities changed" + reviewRecovery);
      let matched = 0, total = 0;
      for (const {page} of reviewPages(sections, reviewBudget)) {
        if (matched === total && pages[total] === page) matched++;
        total++;
      }
      return {view:reviewPageView(changed), matched_pages:matched, total_pages:total,
        complete:matched === total && pages.length === total,
        ...(matched < total && {remaining:{start:matched, end:total}}),
        ...(matched < pages.length && {mismatch_at:matched})};
    },
  });

  Object.defineProperty(review_patch, "pages", {
    value: function pages(file, {remaining = false} = {}) {
      if (typeof remaining !== "boolean") throw new TypeError("review_patch.pages remaining must be boolean");
      const sections = review_patch.sections(file);
      const view = reviewPageView(file.changed);
      if (remaining && file.next_page === undefined) return {view, pages:[]};
      // next_page is 0 or 1. Reuse the emitted prefix length without
      // creating a second page-zero string.
      const skip = remaining && file.next_page === 1 ? file.change_page_0?.length : 0;
      if (remaining && (file.next_page !== (skip ? 1 : 0) ||
          (skip && typeof file.change_page_0 !== "string")))
        throw new Error("invalid review page continuation" + reviewRecovery);
      return {view, pages:Array.from(reviewPages(sections, reviewBudget, false, skip), part => part.page)};
    },
  });
}
