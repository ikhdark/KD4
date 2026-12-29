// Count which literals occur in one matched line, including ones that overlap each other.
function createLiteralClassifier(patterns, literal, ignore_case) {
  // rg visits the tree once and emits candidate lines. A bounded literal
  // automaton classifies each line once, retaining duplicate pattern ids
  // and matches hidden by rg's leftmost union (e.g. he / she / hers).
  // No JS regex executes user patterns. Multi-literal folding is ASCII;
  // single-pattern regex searches retain ripgrep's Unicode semantics.
  const fold = text => ignore_case ? text.replace(/[A-Z]/g, c => c.toLowerCase()) : text;
  const trie = [{ next: new Map(), fail: 0, output: [] }];
  if (literal) {
    patterns.forEach((item, index) => {
      let state = 0;
      for (const char of fold(item.pattern)) {
        if (!trie[state].next.has(char)) {
          trie[state].next.set(char, trie.length);
          trie.push({ next: new Map(), fail: 0, output: [] });
        }
        state = trie[state].next.get(char);
      }
      trie[state].output.push(index);
    });
    const queue = [...trie[0].next.values()];
    for (let at = 0; at < queue.length; ++at) {
      const state = queue[at];
      for (const [char, child] of trie[state].next) {
        let fallback = trie[state].fail;
        while (fallback && !trie[fallback].next.has(char)) fallback = trie[fallback].fail;
        trie[child].fail = trie[fallback].next.get(char) ?? 0;
        trie[child].output.push(...trie[trie[child].fail].output);
        queue.push(child);
      }
    }
  }
  const classify = (text, recordMatch) => {
    const counts = patterns.map(() => 0), next = patterns.map(() => 0);
    let state = 0, end = 0;
    for (const char of fold(text)) {
      end += char.length;
      while (state && !trie[state].next.has(char)) state = trie[state].fail;
      state = trie[state].next.get(char) ?? 0;
      for (const index of trie[state].output) {
        const start = end - patterns[index].pattern.length;
        if (start >= next[index]) {
          ++counts[index];
          next[index] = end;
          recordMatch?.(start, end);
        }
      }
    }
    return counts;
  };
  return classify;
}
