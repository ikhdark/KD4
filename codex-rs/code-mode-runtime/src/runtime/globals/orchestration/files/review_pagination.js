function installReviewPagination(reviewBudget) {
  // Rejoin the bounded preview and exact overflow from the same verified snapshots.
  // The section cap can omit headers; a skipped large body can precede a smaller visible one.
  const reviewRecovery = "; inspect original rows and review.readbacks";
  Object.defineProperty(review_patch, "sections", {
    value: function sections(file) {
      const view = file.changed;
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
    },
  });

  // Page the verified sections, not the preview. Keep hunks together
  // where possible; never abbreviate a long line or normalize endings.
  Object.defineProperty(review_patch, "pages", {
    value: function pages(file, {preferred = false} = {}) {
      const context = preferred && file.preferred_view === "context" && file.complete;
      const sections = context ? file.sections : review_patch.sections(file);
      const pages = [];
      let page = "", budget = reviewBudget();
      const flush = () => {
        if (page) pages.push(page);
        page = "";
        budget = reviewBudget();
      };
      const coord = side => (side.count ? side.start : side.start - 1) + "," + side.count;
      const body = (sign, text) => text === "" ? "" : sign + text.replace(/\n(?!$)/g, "\n" + sign) +
        (text.endsWith("\n") ? "" : "\n\\ No newline at end of file\n");
      for (const {before, after} of sections) {
        const hunk = "@@ -" + coord(before) + " +" + coord(after) + " @@\n" +
          body("-", before.text) + body("+", after.text);
        if (!budget.sections || hunk.length > budget.remaining) flush();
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
          if (end < hunk.length) flush();
        }
        budget.sections--;
      }
      flush();
      return {view:!context && (file.changed?.complete || file.changed?.remaining) ? "changes" : "context", pages};
    },
  });
}
