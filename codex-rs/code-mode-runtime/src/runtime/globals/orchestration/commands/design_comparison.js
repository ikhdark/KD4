// Compare competing designs: each is applied to its own copy of the checkout as it is now, and the
// same commands run in every copy. The checkout itself is never changed.
(() => {
  const DesignStatus = Object.freeze({
    Measured: "measured", Prepared: "prepared",
    EditFailed: "edit_failed", PrepareFailed: "prepare_failed", MeasureFailed: "measure_failed",
  });
  const baseline = "current";
  const elapsed = "elapsed_ms";
  const maxDesigns = 6, maxRuns = 20, maxPaths = 50, maxErrorText = 2_000;
  const snapshotIndex = "compare-designs.index";
  const snapshotMessage = "Copy of a checkout for compare_designs";
  // The commit only holds the copies. No branch names it, so Git drops it later.
  const identity = Object.fromEntries(["AUTHOR", "COMMITTER"].flatMap(role =>
    [[`GIT_${role}_NAME`, "compare_designs"], [`GIT_${role}_EMAIL`, "compare_designs@localhost"]]));

  const now = () => globalThis.__codex_monotonic_now();
  const isCommand = value => value !== null && typeof value === "object" &&
    ["program", "cmd", "script_body"].some(key => typeof value[key] === "string");

  async function git(workdir, args, env, codes = [0]) {
    const done = await run_command({ program: "git", args: ["-c", "core.longpaths=true", ...args],
      ...(workdir && { workdir }), ...(env && { env }) }, { expected_exit_code: codes });
    if (done.streams_complete !== true)
      throw Object.assign(new Error("git " + args[0] + " did not complete"), { evidence: done });
    return done.stdout.trim();
  }

  // Everything that Git does not ignore, staged or not, as one commit beside the live index.
  async function snapshot(copy) {
    const index = await git(copy, ["rev-parse", "--absolute-git-dir"]) + "/" + snapshotIndex;
    const env = { ...identity, GIT_INDEX_FILE: index };
    await git(undefined, ["read-tree", "HEAD"], env);
    // Git refuses to exclude a path that it ignores. check-ignore prints those, and fails for none.
    const scratch = [...new Set([".local/scratch", scratchDir])];
    const ignored = (await git(undefined, ["check-ignore", "--", ...scratch], undefined, [0, 1])).split("\n");
    const others = scratch.filter(path => !ignored.includes(path)).map(path => ":(exclude)" + path);
    await git(undefined, ["add", "--all", "--", ":/", ...others], env);
    const tree = await git(undefined, ["write-tree"], env);
    return git(undefined, ["commit-tree", tree, "-p", "HEAD", "-m", snapshotMessage], env);
  }

  async function changesOf(root) {
    await git(root, ["add", "--all"]);
    const rows = (await git(root, ["diff", "--cached", "--numstat", "--no-renames"])).split("\n").filter(Boolean)
      .map(line => line.split("\t"));
    const total = column => rows.reduce((sum, row) => sum + (Number(row[column]) || 0), 0);
    return { files: rows.length, added: total(0), removed: total(1),
      paths: rows.slice(0, maxPaths).map(row => row.slice(2).join("\t")) };
  }

  const failure = cause => {
    const shown = cause?.evidence?.output;
    const text = typeof shown === "string" && shown ? "\n" + shown.slice(-maxErrorText) : "";
    return (cause instanceof Error ? cause.message : String(cause)) + text;
  };

  function summarize(values, current) {
    const sorted = [...values].sort((left, right) => left - right);
    const middle = sorted.length >> 1;
    const median = sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
    const summary = { values, median, min: sorted[0], max: sorted.at(-1) };
    if (current?.values.length) {
      if (current.median !== 0) summary.of_current = median / current.median;
      summary.separated = summary.max < current.min || summary.min > current.max;
    }
    return summary;
  }

  // One number is named by the caller's function; several come with their names.
  function metricsOf(read, done, ms) {
    if (read === undefined) return { [elapsed]: ms };
    const found = read(done);
    const metrics = typeof found === "number" ? { value: found } : found;
    const entries = metrics && typeof metrics === "object" ? Object.entries(metrics) : [];
    if (!entries.length || entries.some(([, value]) => !Number.isFinite(value)))
      throw new TypeError("read must return a finite number or an object of finite numbers");
    return { ...metrics, [elapsed]: ms };
  }

  async function compare(designs, { prepare, measure, read, runs = 5, keep = false } = {}) {
    const names = designs && typeof designs === "object" ? Object.keys(designs) : [];
    if (!names.length || names.length > maxDesigns ||
        names.some(name => !/^[\w-]{1,32}$/.test(name) || name === baseline || typeof designs[name] !== "function"))
      throw new TypeError(`compare_designs requires 1–${maxDesigns} designs as {name: async root => edits}, with names of letters, digits, _ or - other than "${baseline}"`);
    if (new Set(names.map(name => name.toLowerCase())).size !== names.length)
      throw new TypeError("design names must differ in more than case");
    const commands = [prepare, measure].filter(command => command !== undefined);
    if (!commands.length || !commands.every(isCommand))
      throw new TypeError("compare_designs requires prepare or measure: exec_command arguments to run in every copy");
    if (commands.some(({ workdir }) => workdir !== undefined && (typeof workdir !== "string" || /^([a-zA-Z]:|[\\/])/.test(workdir))))
      throw new TypeError("workdir must be relative: the command runs at the same place of every copy");
    if (!Number.isInteger(runs) || runs < 1 || runs > maxRuns)
      throw new TypeError(`runs must be an integer from 1 through ${maxRuns}`);
    if (read !== undefined && (typeof read !== "function" || measure === undefined))
      throw new TypeError("read is a function of the result of measure");

    const prefix = await git(undefined, ["rev-parse", "--show-prefix"]);
    const head = await git(undefined, ["rev-parse", "--verify", "HEAD"]);
    const id = Date.now().toString(36);
    const copies = [];
    const copy = async (name, args) => {
      const path = `${scratchDir}/design-${id}-${name}`;
      const entry = { name, path, root: undefined };
      // Known before it exists, so that one which was only made in part is removed too.
      copies.push(entry);
      await git(undefined, ["worktree", "add", "--detach", "--quiet", ...args(path)]);
      entry.root = await git(path, ["rev-parse", "--show-toplevel"]);
      return entry;
    };
    const remove = async ({ path }) => {
      await git(undefined, ["worktree", "remove", "--force", path]).catch(() => {});
      // Git leaves a folder that held a junction, as npm workspaces make them. rd removes the
      // junction and not what it leads to. The names here need no quotes.
      const folder = path.replaceAll("/", "\\");
      const done = await run_command({ program: "cmd",
        args: ["/d", "/c", `if exist ${folder} rd /s /q ${folder} & if exist ${folder} exit 3`] }, { expected_exit_code: [0, 3] });
      if (done.exit_code !== 0) throw new Error("a program still holds " + path);
    };
    const inCopy = ({ workdir = "", ...command }, root) =>
      ({ ...command, workdir: [root, prefix, workdir].filter(Boolean).join("/").replace(/\/+/g, "/") });
    const run = async (command, root) => {
      const started = now();
      const done = await run_command(inCopy(command, root), { expected_exit_code: 0 });
      return { done, ms: Math.round(now() - started) };
    };

    const result = { base: undefined, head, runs: measure ? runs : 0, designs: [] };
    let failed;
    try {
      const first = await copy(baseline, path => ["--no-checkout", path, "HEAD"]);
      result.base = await snapshot(first.path);
      await git(first.path, ["reset", "--hard", "--quiet", result.base]);
      const made = await Promise.allSettled(names.map(name => copy(name, path => [path, result.base])));
      const refused = made.find(({ status }) => status === BatchStatus.Rejected);
      if (refused) throw refused.reason;

      const rows = copies.map(({ name, root }) => ({ name, root, status: undefined, samples: [] }));
      for (const row of rows) {
        try {
          if (row.name !== baseline) await designs[row.name](row.root);
          row.changes = await changesOf(row.root);
        } catch (cause) {
          Object.assign(row, { status: DesignStatus.EditFailed, error: failure(cause) });
          continue;
        }
        if (prepare === undefined) continue;
        try {
          row.prepare_ms = (await run(prepare, row.root)).ms;
          row.status = DesignStatus.Prepared;
        } catch (cause) {
          Object.assign(row, { status: DesignStatus.PrepareFailed, error: failure(cause) });
        }
      }
      // Every round starts with another design, so that none always runs on a warmer machine.
      const ready = rows.filter(row => row.error === undefined);
      for (let round = 0; measure !== undefined && round < runs; ++round) {
        for (let turn = 0; turn < ready.length; ++turn) {
          const row = ready[(round + turn) % ready.length];
          if (row.error !== undefined) continue;
          try {
            const { done, ms } = await run(measure, row.root);
            row.samples.push(metricsOf(read, done, ms));
          } catch (cause) {
            Object.assign(row, { status: DesignStatus.MeasureFailed, error: failure(cause) });
          }
        }
      }
      let current;
      for (const { samples, root, ...row } of rows) {
        const entry = { ...row, ...(keep && { root }) };
        if (samples.length) {
          if (entry.error === undefined) entry.status = DesignStatus.Measured;
          const metrics = Object.keys(samples[0]).map(key =>
            [key, summarize(samples.map(sample => sample[key]), current?.[key])]);
          entry.metrics = Object.fromEntries(metrics);
          if (row.name === baseline) current = entry.metrics;
        }
        result.designs.push(entry);
      }
      return result;
    } catch (cause) {
      failed = cause;
      throw cause;
    } finally {
      // Only the copies that this call made. After a failure nothing can use them, so keep has no say.
      if (!keep || failed) {
        const removed = await Promise.allSettled(copies.map(remove));
        const left = copies.filter((_, at) => removed[at].status === BatchStatus.Rejected).map(({ path }) => path);
        if (left.length) {
          result.left_behind = left;
          if (failed instanceof Error) failed.message += "; copies left behind: " + left.join(", ");
        }
      }
    }
  }

  Object.defineProperty(globalThis, "compare_designs", {
    value: async function compare_designs(designs, options) { return compare(designs, options); },
  });
})();
