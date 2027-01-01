// Narrows a failed check to the changes that break it, by running it in a private copy of the checkout.
(() => {
  const Verdict = Object.freeze({
    Yours: "yours", Others: "others", Together: "together", NotInFiles: "not_in_files", Unclear: "unclear",
  });
  const Result = Object.freeze({Passes: "passes", SameFailure: "same_failure", OtherFailure: "other_failure", NoResult: "no_result"});
  const needsSingleCommand = "the failed launch has several commands, computed words or piped input, so it cannot run again by itself; launch the check alone with program and args and pass the call_id of that failure";
  const nothingChanged = "no tracked or new file changed since the check last passed";
  const copyDiffers = "on the files that passed the check fails in another way in the private copy, so the copy lacks something that the check needs, such as an ignored file";
  const writtenMeanwhile = "files were written while one of the two runs read them or right after, so their content then is not known";
  const passesThere = "the check passes in the private copy even with every change, so the failure needs something that the copy lacks or that has changed since";
  const noResult = "a run in the private copy gave no result; see runs";
  const outOfRuns = "max_runs was reached; files still holds more than one candidate";
  const onlyTogether = "no smaller part of these files fails in the same way";
  // The copy is written by Git: the first time that is every file.
  const prepareTimeout = 330_000;

  const native = (operation, rest, options) => capability("failed_check")({operation, ...rest}, options);

  Object.defineProperty(globalThis, "isolate_failure", {
    value: async function isolate_failure(call_id, options = {}) {
      const {max_runs = 6} = options;
      if (call_id !== undefined && typeof call_id !== "string")
        throw new TypeError("isolate_failure expects the call_id of a failed check");
      if (!Number.isInteger(max_runs) || max_runs < 2 || max_runs > 12)
        throw new TypeError("invalid max_runs: expected an integer from 2 through 12");
      const plan = await native("plan", call_id === undefined ? {} : {call_id});
      if (plan.reason) return {verdict: Verdict.Unclear, files: [], reason: plan.reason, runs: []};
      const id = {call_id: plan.call_id};
      const paths = files => files.map(file => file.path);
      const yours = paths(plan.yours), others = paths(plan.others);
      // Files that the output names are the likeliest ones.
      const likely = paths(plan.yours.filter(file => file.in_output));
      const runs = [];
      let copy;
      const finish = (verdict, files, reason) =>
        ({verdict, files, ...(reason && {reason}), command: plan.command, runs, ...(copy && {copy})});
      if (!yours.length && !others.length) return finish(Verdict.NotInFiles, [], nothingChanged);
      if (!plan.can_rerun) return finish(Verdict.Unclear, [...yours, ...others], needsSingleCommand);

      const run = async changes => {
        const launch = await native("prepare", {...id, lease, paths: changes}, {timeout_ms: prepareTimeout});
        copy = {workdir: launch.workdir, env: launch.env};
        let terminal, output;
        try {
          const done = await run_command(launch, {expected_exit_code: 0});
          ({terminal, output} = done);
        } catch (error) {
          terminal = error?.evidence?.terminal;
          // Nothing ran, for example because the program is missing in the copy.
          if (!terminal) {
            runs.push({changes, result: Result.NoResult, output_tail: String(error?.message ?? error).slice(0, 1_500)});
            return Result.NoResult;
          }
          output = error.evidence.output ?? error.evidence.observations?.map(row => row.output ?? "").join("") ?? terminal.output;
        }
        const exit_code = terminal.exit_code;
        const ended = terminal.process_exited === true && Number.isInteger(exit_code);
        const {result} = ended
          ? await native("judge", {...id, exit_code, output: output ?? ""}) : {result: Result.NoResult};
        // The output of the original failure is known, and that of a pass says nothing.
        const is_new = result === Result.OtherFailure || result === Result.NoResult;
        runs.push({changes, result, ...(is_new && {exit_code, output_tail: String(output ?? "").slice(-1_500)})});
        return result;
      };

      const uncertain = files => files.some(path => plan.unsettled.includes(path));
      const {lease} = await native("lease", id);
      try {
        const base = await run([]);
        if (base !== Result.Passes && plan.unsettled.length)
          return finish(Verdict.Unclear, plan.unsettled, writtenMeanwhile);
        if (base === Result.SameFailure) return finish(Verdict.NotInFiles, []);
        if (base !== Result.Passes)
          return finish(Verdict.Unclear, [...yours, ...others], base === Result.NoResult ? noResult : copyDiffers);
        if (!yours.length) return finish(Verdict.Others, others);
        const result = await run(yours);
        if (result === Result.Passes) {
          if (uncertain(yours)) return finish(Verdict.Unclear, yours, writtenMeanwhile);
          return others.length ? finish(Verdict.Others, others) : finish(Verdict.Unclear, yours, passesThere);
        }
        if (result === Result.NoResult) return finish(Verdict.Unclear, [...yours, ...others], noResult);
        if (result !== Result.SameFailure)
          return others.length ? finish(Verdict.Together, [...yours, ...others]) : finish(Verdict.Unclear, yours, copyDiffers);
        // Halve the candidates while one half alone fails in the same way. A half that fails otherwise
        // only lacks files that it depends on, and says nothing.
        let files = yours, guess = likely;
        while (files.length > 1) {
          const middle = Math.ceil(files.length / 2);
          const first = guess.length && guess.length < files.length ? guess : files.slice(0, middle);
          guess = [];
          let smaller;
          for (const half of [first, files.filter(path => !first.includes(path))]) {
            if (runs.length >= max_runs) return finish(Verdict.Yours, files, outOfRuns);
            if (await run(half) === Result.SameFailure) {
              smaller = half;
              break;
            }
          }
          if (!smaller) return finish(Verdict.Yours, files, onlyTogether);
          files = smaller;
        }
        return finish(Verdict.Yours, files);
      } finally {
        await native("release", {lease});
      }
    },
  });
})();
