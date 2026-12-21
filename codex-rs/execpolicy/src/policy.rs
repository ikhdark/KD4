use crate::decision::Decision;
use crate::error::Error;
use crate::error::Result;
use crate::executable_name::executable_lookup_key;
use crate::rule::NetworkRule;
use crate::rule::PatternToken;
use crate::rule::PrefixPattern;
use crate::rule::PrefixRule;
use crate::rule::RuleMatch;
use crate::rule::RuleRef;
use codex_utils_absolute_path::AbsolutePathBuf;
use multimap::MultiMap;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

type HeuristicsFallback<'a> = Option<&'a dyn Fn(&[String]) -> Decision>;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MatchOptions {
    pub resolve_host_executables: bool,
}

#[derive(Clone)]
pub struct Policy {
    rules_by_program: MultiMap<String, RuleRef>,
    network_rules: Vec<NetworkRule>,
    basename_rules: MultiMap<String, RuleRef>,
    host_executables_by_name: Arc<HashMap<String, Arc<[AbsolutePathBuf]>>>,
    // Identities are valid while the corresponding Arcs are retained by the indexes.
    managed_basename_rules: HashSet<usize>,
}

impl fmt::Debug for Policy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Render rules, not the in-memory addresses used for identity lookup.
        let managed_rules: Vec<_> = self
            .basename_rules
            .iter_all()
            .flat_map(|(_, rules)| rules)
            .filter(|rule| self.managed_basename_rules.contains(&rule_id(rule)))
            .collect();
        formatter
            .debug_struct("Policy")
            .field("rules_by_program", &self.rules_by_program)
            .field("network_rules", &self.network_rules)
            .field("basename_rules", &self.basename_rules)
            .field("host_executables_by_name", &self.host_executables_by_name)
            .field("managed_basename_rules", &managed_rules)
            .finish()
    }
}

impl Policy {
    pub fn new(rules_by_program: MultiMap<String, RuleRef>) -> Self {
        Self::from_parts(rules_by_program, Vec::new(), HashMap::new())
    }

    /// `host_executables_by_name` keys must use native executable identity: on Windows,
    /// lowercase names without .exe/.cmd/.bat/.com; elsewhere, exact basenames.
    pub fn from_parts(
        rules_by_program: MultiMap<String, RuleRef>,
        network_rules: Vec<NetworkRule>,
        host_executables_by_name: HashMap<String, Arc<[AbsolutePathBuf]>>,
    ) -> Self {
        Self::from_shared_parts(
            rules_by_program,
            network_rules,
            Arc::new(host_executables_by_name),
        )
    }

    pub(crate) fn from_shared_parts(
        rules_by_program: MultiMap<String, RuleRef>,
        network_rules: Vec<NetworkRule>,
        host_executables_by_name: Arc<HashMap<String, Arc<[AbsolutePathBuf]>>>,
    ) -> Self {
        Self::from_parts_with_authority(
            rules_by_program,
            network_rules,
            host_executables_by_name,
            &HashSet::new(),
        )
    }

    fn from_parts_with_authority(
        mut rules_by_program: MultiMap<String, RuleRef>,
        network_rules: Vec<NetworkRule>,
        host_executables_by_name: Arc<HashMap<String, Arc<[AbsolutePathBuf]>>>,
        managed: &HashSet<usize>,
    ) -> Self {
        let mut basename_rules = MultiMap::new();
        let mut managed_basename_rules = HashSet::new();
        for (program, rules) in rules_by_program.iter_all_mut() {
            if rules.len() > 1 {
                let mut seen = HashSet::new();
                // Last wins for equally specific diagnostic reasons. Retain that
                // occurrence, and keep separately authorized rules distinct.
                rules.reverse();
                rules.retain(|rule| {
                    seen.insert((Arc::clone(rule), managed.contains(&rule_id(rule))))
                });
                rules.reverse();
            }
            if !program.contains(['/', '\\']) {
                let basename = executable_lookup_key(program);
                for rule in rules {
                    if managed.contains(&rule_id(rule)) {
                        managed_basename_rules.insert(rule_id(rule));
                    }
                    basename_rules.insert(basename.clone(), Arc::clone(rule));
                }
            }
        }
        if cfg!(windows) {
            for (_, rules) in basename_rules.iter_all_mut() {
                // Stable sort: preserve declaration order within an exact spelling.
                rules.sort_by(|first, second| first.program().cmp(second.program()));
            }
        }
        Self {
            rules_by_program,
            network_rules,
            basename_rules,
            host_executables_by_name,
            managed_basename_rules,
        }
    }

    pub fn empty() -> Self {
        Self::new(MultiMap::new())
    }

    pub fn rules(&self) -> &MultiMap<String, RuleRef> {
        &self.rules_by_program
    }

    pub fn network_rules(&self) -> &[NetworkRule] {
        &self.network_rules
    }

    pub fn host_executables(&self) -> &HashMap<String, Arc<[AbsolutePathBuf]>> {
        &self.host_executables_by_name
    }

    pub fn get_allowed_prefixes(&self) -> Vec<Vec<String>> {
        let mut prefixes = Vec::new();

        for (_program, rules) in self.rules_by_program.iter_all() {
            for rule in rules {
                if rule.decision != Decision::Allow {
                    continue;
                }

                let mut prefix = Vec::with_capacity(rule.pattern.rest.len() + 1);
                prefix.push(rule.pattern.first.as_ref().to_string());
                prefix.extend(rule.pattern.rest.iter().map(render_pattern_token));
                prefixes.push(prefix);
            }
        }

        prefixes.sort();
        prefixes.dedup();
        prefixes
    }

    pub fn add_prefix_rule(&mut self, prefix: &[String], decision: Decision) -> Result<()> {
        let (first_token, rest) = prefix
            .split_first()
            .ok_or_else(|| Error::InvalidPattern("prefix cannot be empty".to_string()))?;

        let rest = rest
            .iter()
            .map(|token| PatternToken::single(token.clone()))
            .collect::<Result<Vec<_>>>()?;
        crate::rule::validate_program_name(first_token)?;
        let first_token = first_token.clone();
        let rule: RuleRef = Arc::new(PrefixRule {
            pattern: PrefixPattern {
                first: Arc::from(first_token.as_str()),
                rest: rest.into(),
            },
            decision,
            justification: None,
        });

        let replaces = |existing: &RuleRef| {
            **existing == *rule && !self.managed_basename_rules.contains(&rule_id(existing))
        };
        if let Some(rules) = self.rules_by_program.get_vec_mut(&first_token) {
            rules.retain(|existing| !replaces(existing));
        }
        if !first_token.contains(['/', '\\']) {
            let basename = executable_lookup_key(&first_token);
            if let Some(rules) = self.basename_rules.get_vec_mut(&basename) {
                rules.retain(|existing| !replaces(existing));
                let index = rules.partition_point(|existing| existing.program() <= rule.program());
                rules.insert(index, Arc::clone(&rule));
            } else {
                self.basename_rules.insert(basename, Arc::clone(&rule));
            }
        }
        self.rules_by_program.insert(first_token, rule);
        Ok(())
    }

    pub fn set_host_executable_paths(&mut self, name: String, paths: Vec<AbsolutePathBuf>) {
        Arc::make_mut(&mut self.host_executables_by_name)
            .insert(executable_lookup_key(&name), paths.into());
    }

    pub fn merge_overlay(&self, overlay: &Policy) -> Policy {
        self.merge(overlay, /*overlay_is_managed*/ false)
    }

    /// Managed forbidden basename rules apply independently of user host mappings.
    /// Prompt rules keep the ordinary host-path gate for resolved executable paths.
    pub fn merge_requirements(&self, requirements: &Policy) -> Policy {
        self.merge(requirements, /*overlay_is_managed*/ true)
    }

    fn merge(&self, overlay: &Policy, overlay_is_managed: bool) -> Policy {
        let mut combined_rules = self.rules_by_program.clone();
        for (program, rules) in overlay.rules_by_program.iter_all() {
            for rule in rules {
                combined_rules.insert(program.clone(), rule.clone());
            }
        }

        let mut combined_network_rules = self.network_rules.clone();
        combined_network_rules.extend(overlay.network_rules.iter().cloned());

        let mut host_executables_by_name = self.host_executables_by_name.clone();
        if !overlay.host_executables_by_name.is_empty() {
            Arc::make_mut(&mut host_executables_by_name).extend(
                overlay
                    .host_executables_by_name
                    .iter()
                    .map(|(name, paths)| (name.clone(), paths.clone())),
            );
        }

        let mut managed = self.managed_basename_rules.clone();
        managed.extend(overlay.managed_basename_rules.iter().copied());
        if overlay_is_managed {
            managed.extend(
                overlay
                    .basename_rules
                    .iter_all()
                    .flat_map(|(_, rules)| rules)
                    .filter(|rule| rule.decision == Decision::Forbidden)
                    .map(rule_id),
            );
        }
        Self::from_parts_with_authority(
            combined_rules,
            combined_network_rules,
            host_executables_by_name,
            &managed,
        )
    }

    /// Projects rules into the proxy's host-wide permissions. Protocol records the
    /// originating request; the last non-prompt decision applies to the whole host.
    pub fn compiled_network_domains(&self) -> (Vec<String>, Vec<String>) {
        let mut allowed = Vec::new();
        let mut denied = Vec::new();
        let mut seen = HashSet::new();

        for rule in self.network_rules.iter().rev() {
            if rule.decision == Decision::Prompt || !seen.insert(&rule.host) {
                continue;
            }
            match rule.decision {
                Decision::Allow => allowed.push(rule.host.clone()),
                Decision::Forbidden => denied.push(rule.host.clone()),
                Decision::Prompt => {}
            }
        }
        allowed.reverse();
        denied.reverse();
        (allowed, denied)
    }

    pub fn check<F>(&self, cmd: &[String], heuristics_fallback: &F) -> Evaluation
    where
        F: Fn(&[String]) -> Decision,
    {
        self.check_with_options(cmd, heuristics_fallback, &MatchOptions::default())
    }

    pub fn check_with_options<F>(
        &self,
        cmd: &[String],
        heuristics_fallback: &F,
        options: &MatchOptions,
    ) -> Evaluation
    where
        F: Fn(&[String]) -> Decision,
    {
        let matched_rules =
            self.matches_for_command_with_options(cmd, Some(heuristics_fallback), options);
        Evaluation::from_matches(matched_rules)
    }

    /// Checks multiple commands and aggregates the results.
    ///
    /// # Panics
    /// Panics if `commands` is empty.
    pub fn check_multiple<Commands, F>(
        &self,
        commands: Commands,
        heuristics_fallback: &F,
    ) -> Evaluation
    where
        Commands: IntoIterator,
        Commands::Item: AsRef<[String]>,
        F: Fn(&[String]) -> Decision,
    {
        self.check_multiple_with_options(commands, heuristics_fallback, &MatchOptions::default())
    }

    /// Checks a nonempty command collection with executable resolution options.
    ///
    /// # Panics
    /// Panics if `commands` is empty.
    pub fn check_multiple_with_options<Commands, F>(
        &self,
        commands: Commands,
        heuristics_fallback: &F,
        options: &MatchOptions,
    ) -> Evaluation
    where
        Commands: IntoIterator,
        Commands::Item: AsRef<[String]>,
        F: Fn(&[String]) -> Decision,
    {
        let matched_rules: Vec<RuleMatch> = commands
            .into_iter()
            .flat_map(|command| {
                self.matches_for_command_with_options(
                    command.as_ref(),
                    Some(heuristics_fallback),
                    options,
                )
            })
            .collect();

        Evaluation::from_matches(matched_rules)
    }

    /// Returns matching rules for the given command. If no rules match and
    /// `heuristics_fallback` is provided, returns a single
    /// `HeuristicsRuleMatch` with the decision rendered by
    /// `heuristics_fallback`.
    ///
    /// If `heuristics_fallback.is_some()`, then the returned vector is
    /// guaranteed to be non-empty.
    pub fn matches_for_command(
        &self,
        cmd: &[String],
        heuristics_fallback: HeuristicsFallback<'_>,
    ) -> Vec<RuleMatch> {
        self.matches_for_command_with_options(cmd, heuristics_fallback, &MatchOptions::default())
    }

    pub fn matches_for_command_with_options(
        &self,
        cmd: &[String],
        heuristics_fallback: HeuristicsFallback<'_>,
        options: &MatchOptions,
    ) -> Vec<RuleMatch> {
        let mut matched_rules = Vec::new();
        self.visit_matches(cmd, options, |rule, resolved| {
            matched_rules.push(rule.materialize_match(cmd, resolved));
            false
        });
        if matched_rules.is_empty()
            && let Some(fallback) = heuristics_fallback
        {
            matched_rules.push(RuleMatch::HeuristicsRuleMatch {
                command: cmd.to_vec(),
                decision: fallback(cmd),
            });
        }
        matched_rules
    }

    /// Visits borrowed matches; returning true stops observation, never authorization aggregation.
    pub(crate) fn visit_matches(
        &self,
        cmd: &[String],
        options: &MatchOptions,
        mut visit: impl FnMut(&PrefixRule, Option<&AbsolutePathBuf>) -> bool,
    ) -> bool {
        let Some(first) = cmd.first() else {
            return false;
        };
        let mut matched = false;
        if let Some(rules) = self.rules_by_program.get_vec(first) {
            for rule in rules {
                if rule.pattern.matches_args(&cmd[1..]) {
                    matched = true;
                    if visit(rule, None) {
                        return true;
                    }
                }
            }
        }
        if !options.resolve_host_executables {
            return matched;
        }
        // Rules for the resolved executable apply alongside exact-spelling rules,
        // so an allow rule for one spelling cannot shadow a stricter rule for the
        // same program. A bare name resolves through the search path like the
        // exact spelling; only an explicit path is gated by host executables.
        let program = if Path::new(first).file_name().and_then(|name| name.to_str())
            == Some(first.as_str())
        {
            None
        } else {
            let Ok(program) = AbsolutePathBuf::try_from(first.as_str()) else {
                return matched;
            };
            Some(program)
        };
        let Some(filename) = program.as_ref().map_or(Some(first.as_str()), |program| {
            program.as_path().file_name().and_then(|name| name.to_str())
        }) else {
            return matched;
        };
        let basename = executable_lookup_key(filename);
        let host_matches = program.as_ref().is_none_or(|program| {
            self.host_executables_by_name.get(&basename)
                .is_none_or(|paths| paths.iter().any(|path| path == program))
        });
        let Some(rules) = self.basename_rules.get_vec(&basename) else {
            return matched;
        };
        for rule in rules {
            // Rules keyed by this exact spelling were visited above.
            if rule.program() == first {
                continue;
            }
            // Extensionless aliases keep their existing behavior. Explicit suffixes
            // only match that suffix, even though the host-path gate shares an alias.
            let name = rule.program();
            let applicable = if cfg!(windows) {
                name.eq_ignore_ascii_case(filename) || name.eq_ignore_ascii_case(&basename)
            } else {
                name == filename
            };
            if applicable
                && (host_matches || self.managed_basename_rules.contains(&rule_id(rule)))
                && rule.pattern.matches_args(&cmd[1..])
            {
                matched = true;
                if visit(rule, program.as_ref()) {
                    return true;
                }
            }
        }
        matched
    }
}

fn rule_id(rule: &RuleRef) -> usize {
    Arc::as_ptr(rule) as usize
}

fn render_pattern_token(token: &PatternToken) -> String {
    match token {
        PatternToken::Single(value) => value.clone(),
        PatternToken::Alts(alternatives) => format!("[{}]", alternatives.join("|")),
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evaluation {
    pub decision: Decision,
    #[serde(rename = "matchedRules")]
    pub matched_rules: Vec<RuleMatch>,
}

impl Evaluation {
    pub fn is_match(&self) -> bool {
        self.matched_rules
            .iter()
            .any(|rule_match| !matches!(rule_match, RuleMatch::HeuristicsRuleMatch { .. }))
    }

    /// Each command contributes its explicit matches or one heuristic fallback.
    /// An aggregate allow is explicit only if no segment needed that fallback.
    pub fn is_explicitly_allowed(&self) -> bool {
        self.decision == Decision::Allow
            && !self.matched_rules.is_empty()
            && self.matched_rules.iter().all(|rule_match| {
                matches!(rule_match, RuleMatch::PrefixRuleMatch { decision: Decision::Allow, .. })
            })
    }

    /// An explicit rule for the aggregate decision takes precedence over heuristics.
    /// Return its prefix and optional justification, preferring the longest prefix
    /// and the last match on ties, including when the justification is absent.
    pub fn decisive_prefix(&self) -> Option<(&[String], Option<&str>)> {
        self.matched_rules
            .iter()
            .filter_map(|rule_match| match rule_match {
                RuleMatch::PrefixRuleMatch {
                    matched_prefix,
                    decision,
                    justification,
                    ..
                } if *decision == self.decision => {
                    Some((matched_prefix.as_slice(), justification.as_deref()))
                }
                _ => None,
            })
            .max_by_key(|(prefix, _)| prefix.len())
    }

    /// Caller is responsible for ensuring that `matched_rules` is non-empty.
    fn from_matches(matched_rules: Vec<RuleMatch>) -> Self {
        let decision = RuleMatch::most_restrictive_decision(&matched_rules);
        #[expect(clippy::expect_used)]
        let decision = decision.expect("invariant failed: matched_rules must be non-empty");

        Self {
            decision,
            matched_rules,
        }
    }
}
