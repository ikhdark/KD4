/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::fmt;
use std::fmt::Write as _;
use std::mem;

use crate::Allocative;
use crate::SizeOverflow;
use crate::global_root::roots;
use crate::key::Key;
use crate::visitor::NodeKind;
use crate::visitor::Visitor;
use crate::visitor::VisitorImpl;

/// Node in a flamegraph tree.
///
/// Can be written to folded-stack format with [`write`](FlameGraph::write).
#[derive(Default)]
pub struct FlameGraph {
    children: HashMap<Key, FlameGraph>,
    total_size: usize,
    node_size: usize,
}

impl fmt::Debug for FlameGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlameGraph")
            .field("node_size", &self.node_size)
            .field("total_size", &self.total_size)
            .field("child_count", &self.children.len())
            .finish_non_exhaustive()
    }
}

impl Clone for FlameGraph {
    fn clone(&self) -> Self {
        let mut result = Self::default();
        let mut pending = vec![(self, &mut result)];
        while let Some((src, dst)) = pending.pop() {
            dst.node_size = src.node_size;
            dst.total_size = src.total_size;
            dst.children.reserve(src.children.len());
            dst.children.extend(
                src.children
                    .keys()
                    .map(|key| (key.clone(), Self::default())),
            );
            // Insert all nodes before borrowing children for the rest of the walk.
            pending.extend(
                dst.children
                    .iter_mut()
                    .map(|(key, node)| (&src.children[key], node)),
            );
        }
        result
    }
}

impl Drop for FlameGraph {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut pending = Vec::new();
        pending.extend(mem::take(&mut self.children).into_values());
        while let Some(mut node) = pending.pop() {
            pending.extend(mem::take(&mut node.children).into_values());
        }
    }
}

impl FlameGraph {
    pub fn total_size(&self) -> usize {
        self.total_size
    }

    /// Add another flamegraph to this one.
    ///
    /// Panics if the new total would exceed `usize::MAX`.
    pub fn add(&mut self, other: FlameGraph) {
        self.try_add(other).expect("flamegraph size overflow");
    }

    /// Add another flamegraph. On overflow, this graph is unchanged.
    pub fn try_add(&mut self, other: FlameGraph) -> Result<(), SizeOverflow> {
        self.total_size
            .checked_add(other.total_size)
            .ok_or(SizeOverflow)?;
        self.add_fitting(other);
        Ok(())
    }

    // The preflight on the combined total bounds all subtree and local sums.
    fn add_fitting(&mut self, other: FlameGraph) {
        struct Frame {
            key: Key,
            node: FlameGraph,
            siblings: usize,
        }

        let mut pending = Vec::new();
        let mut stack: Vec<Frame> = Vec::new();
        self.add_level(other, &mut pending);
        while let Some((key, mut node, incoming)) = pending.pop() {
            let siblings = pending.len();
            node.add_level(incoming, &mut pending);
            stack.push(Frame {
                key,
                node,
                siblings,
            });
            while stack
                .last()
                .is_some_and(|frame| frame.siblings == pending.len())
            {
                let Frame { key, node, .. } = stack.pop().unwrap();
                let parent = stack.last_mut().map_or(&mut *self, |frame| &mut frame.node);
                parent.children.insert(key, node);
            }
        }
    }

    fn add_level(&mut self, mut incoming: FlameGraph, pending: &mut Vec<(Key, Self, Self)>) {
        self.total_size += incoming.total_size;
        self.node_size += incoming.node_size;
        for (key, child) in mem::take(&mut incoming.children) {
            match self.children.entry(key) {
                Entry::Occupied(entry) => {
                    // Detach only conflicting branches. They are merged and
                    // reattached bottom-up, without scanning unrelated siblings.
                    let (key, node) = entry.remove_entry();
                    pending.push((key, node, child));
                }
                Entry::Vacant(entry) => {
                    entry.insert(child);
                }
            }
        }
    }

    /// Add a child node, merging if it already exists.
    ///
    /// Panics if the new total would exceed `usize::MAX`.
    pub fn add_child(&mut self, key: Key, child: FlameGraph) {
        self.try_add_child(key, child)
            .expect("flamegraph size overflow");
    }

    /// Add a child node. On overflow, this graph is unchanged.
    pub fn try_add_child(&mut self, key: Key, child: FlameGraph) -> Result<(), SizeOverflow> {
        self.total_size = self
            .total_size
            .checked_add(child.total_size)
            .ok_or(SizeOverflow)?;
        match self.children.entry(key) {
            Entry::Occupied(mut entry) => entry.get_mut().add_fitting(child),
            Entry::Vacant(entry) => {
                entry.insert(child);
            }
        }
        Ok(())
    }

    /// Add size to this node.
    ///
    /// Panics if the new total would exceed `usize::MAX`.
    pub fn add_self(&mut self, size: usize) {
        self.try_add_self(size).expect("flamegraph size overflow");
    }

    /// Add size to this node. On overflow, this graph is unchanged.
    pub fn try_add_self(&mut self, size: usize) -> Result<(), SizeOverflow> {
        self.total_size = self.total_size.checked_add(size).ok_or(SizeOverflow)?;
        self.node_size += size;
        Ok(())
    }

    /// Write folded stacks for [`flamegraph.pl`] or [inferno].
    ///
    /// Frames use UTF-8 percent encoding for folded syntax that would otherwise
    /// be interpreted by the consumer (including literal percent signs).
    /// A bare `%` represents an empty label; `%root` names bytes belonging to
    /// the graph's unnamed root. Neither can collide with a supplied label.
    ///
    /// [`flamegraph.pl`]: https://github.com/brendangregg/FlameGraph
    /// [inferno]: https://github.com/jonhoo/inferno
    pub fn write(&self) -> String {
        let mut result = String::new();
        walk(
            self,
            |node| node.children.iter().collect(),
            |node, path| write_size(&mut result, path, node.node_size),
        );
        result
    }
}

fn write_size(output: &mut String, path: &str, size: usize) {
    if size != 0 {
        let path = if path.is_empty() { "%root" } else { path };
        writeln!(output, "{path} {size}").unwrap();
    }
}

fn push_frame(path: &mut String, label: &str) {
    if !path.is_empty() {
        path.push(';');
    }
    if label.is_empty() {
        path.push('%');
        return;
    }
    let first = label.len() - label.trim_start().len();
    let end = label.trim_end().len();
    // A numeric suffix after a space may be read as a differential count.
    let numeric_separator = label.trim_end().rfind(char::is_whitespace).filter(|&i| {
        let token = label[i..end].trim_start();
        let token = token.strip_prefix(['+', '-']).unwrap_or(token);
        token.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && token.bytes().any(|b| b.is_ascii_digit())
    });
    for (i, c) in label.char_indices() {
        if matches!(c, '%' | ';')
            || c.is_control()
            || i < first
            || i >= end
            || i == first && c == '#'
            || Some(i) == numeric_separator
        {
            for b in c.encode_utf8(&mut [0; 4]).as_bytes() {
                write!(path, "%{b:02X}").unwrap();
            }
        } else {
            path.push(c);
        }
    }
}

fn walk<'a, N: Copy>(
    root: N,
    children: impl Fn(N) -> Vec<(&'a Key, N)>,
    mut visit: impl FnMut(N, &str),
) {
    fn sorted<'a, N>(mut children: Vec<(&'a Key, N)>) -> std::vec::IntoIter<(&'a Key, N)> {
        children.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        children.into_iter()
    }

    let mut path = String::new();
    visit(root, &path);
    let mut stack = vec![(0, sorted(children(root)))];
    while let Some((prefix, siblings)) = stack.last_mut() {
        path.truncate(*prefix);
        if let Some((key, child)) = siblings.next() {
            push_frame(&mut path, key);
            visit(child, &path);
            let descendants = children(child);
            if !descendants.is_empty() {
                stack.push((path.len(), sorted(descendants)));
            }
        } else {
            stack.pop();
        }
    }
}

/// A finished flamegraph and its accounting diagnostics.
#[derive(Debug)]
pub struct FlameGraphOutput {
    flamegraph: FlameGraph,
    warnings: String,
}

impl FlameGraphOutput {
    /// The structured graph. Call [`FlameGraph::write`] for folded-stack text.
    pub fn flamegraph(&self) -> &FlameGraph {
        &self.flamegraph
    }

    /// Warnings in an unspecified text format (owned copy).
    pub fn warnings(&self) -> String {
        self.warnings.clone()
    }

    /// Borrow the accounting diagnostics without copying.
    pub fn warnings_str(&self) -> &str {
        &self.warnings
    }

    /// Take the graph and diagnostics without copying.
    pub fn into_parts(self) -> (FlameGraph, String) {
        (self.flamegraph, self.warnings)
    }
}

#[derive(Default, Debug)]
struct TreeNode {
    own_size: usize,
    children: HashMap<Key, usize>,
    warnings: Option<Box<BTreeSet<(usize, usize)>>>,
}

impl TreeNode {
    fn warn(&mut self, declared: usize, children: usize) {
        self.warnings
            .get_or_insert_with(Box::default)
            .insert((declared, children));
    }

    fn write_warnings(&self, output: &mut String, path: &str) {
        if let Some(warnings) = &self.warnings {
            for &(declared, children) in warnings.iter() {
                writeln!(
                    output,
                    "Incorrect size declaration for node `{path}`, size of self: {declared}, size of inline children: {children}"
                ).unwrap();
            }
        }
    }
}

#[derive(Debug)]
struct VisitFrame {
    node: usize,
    declared: usize,
    children: usize,
}

#[derive(Eq, PartialEq, Hash, Clone, Copy, Debug)]
struct VisitedSharedPointer(*const ());
// The pointer is used solely as an identity token, never dereferenced.
unsafe impl Send for VisitedSharedPointer {}

/// Build a flamegraph from given root objects.
///
/// The same shared allocation is counted once across all visits by this
/// builder. Keep visited shared allocations alive and their identities stable
/// until all visits complete; use a separate builder for each independent
/// snapshot. A graph collected during mutation is not an atomic snapshot.
///
/// # Example
///
/// ```
/// use allocative::Allocative;
/// use allocative::FlameGraphBuilder;
///
/// #[derive(Allocative)]
/// struct Foo {
///     data: String,
/// }
///
/// let foo = Foo { data: "Hello, world!".to_owned() };
/// let mut builder = FlameGraphBuilder::default();
/// builder.visit_root(&foo);
/// let output = builder.finish();
/// let flamegraph_src = output.flamegraph().write();
/// ```
#[derive(Debug)]
pub struct FlameGraphBuilder {
    visited_shared: HashSet<VisitedSharedPointer>,
    nodes: Vec<TreeNode>,
    frames: Vec<VisitFrame>,
    entered_root_visitor: bool,
    total_size: usize,
    overflowed: bool,
    has_warnings: bool,
    incomplete: BTreeMap<&'static str, usize>,
}

impl Default for FlameGraphBuilder {
    fn default() -> Self {
        Self {
            visited_shared: HashSet::new(),
            nodes: vec![TreeNode::default()],
            frames: Vec::new(),
            entered_root_visitor: false,
            total_size: 0,
            overflowed: false,
            has_warnings: false,
            incomplete: BTreeMap::new(),
        }
    }
}

impl FlameGraphBuilder {
    pub fn root_visitor(&mut self) -> Visitor<'_> {
        assert!(!self.entered_root_visitor);
        self.entered_root_visitor = true;
        Visitor {
            visitor: self,
            node_kind: NodeKind::Root,
            #[cfg(feature = "serde_json")]
            json_depth: 0,
        }
    }

    /// Collect tree sizes starting from the given root in this snapshot.
    pub fn visit_root(&mut self, root: &dyn Allocative) {
        let mut visitor = self.root_visitor();
        root.visit(&mut visitor);
        visitor.exit();
    }

    /// Collect data from global roots registered with
    /// [`register_root`](crate::register_root).
    pub fn visit_global_roots(&mut self) {
        for &root in roots().iter() {
            self.visit_root(root);
        }
    }

    fn check_finished(&self) -> Result<(), SizeOverflow> {
        assert!(self.frames.is_empty());
        assert!(!self.entered_root_visitor);
        if self.overflowed {
            Err(SizeOverflow)
        } else {
            Ok(())
        }
    }

    fn walk(&self, visit: impl FnMut(&TreeNode, &str)) {
        let mut visit = visit;
        walk(
            0,
            |id| {
                self.nodes[id]
                    .children
                    .iter()
                    .map(|(key, &child)| (key, child))
                    .collect()
            },
            |id, path| visit(&self.nodes[id], path),
        );
    }

    /// Finish building the flamegraph. Panics on size overflow.
    pub fn finish(self) -> FlameGraphOutput {
        self.try_finish().expect("flamegraph size overflow")
    }

    /// Finish building the flamegraph, reporting size overflow as an error.
    pub fn try_finish(self) -> Result<FlameGraphOutput, SizeOverflow> {
        self.check_finished()?;
        let mut warnings = String::new();
        if self.has_warnings {
            self.walk(|node, path| node.write_warnings(&mut warnings, path));
        }
        self.write_incomplete(&mut warnings);
        // Every parent is allocated before its children. Move children into
        // parents bottom-up, without recursion or sorting.
        let mut graphs: Vec<_> = self.nodes.iter().map(|_| FlameGraph::default()).collect();
        for (id, node) in self.nodes.into_iter().enumerate().rev() {
            let mut graph = FlameGraph::default();
            graph.add_self(node.own_size);
            graph.children.reserve(node.children.len());
            for (key, child) in node.children {
                graph.add_child(key, mem::take(&mut graphs[child]));
            }
            graphs[id] = graph;
        }
        Ok(FlameGraphOutput {
            flamegraph: mem::take(&mut graphs[0]),
            warnings,
        })
    }

    /// Return folded-stack text, discarding accounting warnings.
    ///
    /// Panics on size overflow. Use [`Self::try_finish_and_write_flame_graph`]
    /// to retain warnings and handle overflow.
    pub fn finish_and_write_flame_graph(self) -> String {
        self.write_finished(false)
            .expect("flamegraph size overflow")
            .0
    }

    /// Return folded-stack text and its warnings, without building a second tree.
    pub fn try_finish_and_write_flame_graph(self) -> Result<(String, String), SizeOverflow> {
        self.write_finished(true)
    }

    fn write_finished(self, collect_warnings: bool) -> Result<(String, String), SizeOverflow> {
        self.check_finished()?;
        let mut text = String::new();
        let mut warnings = String::new();
        self.walk(|node, path| {
            write_size(&mut text, path, node.own_size);
            if collect_warnings {
                node.write_warnings(&mut warnings, path);
            }
        });
        if collect_warnings {
            self.write_incomplete(&mut warnings);
        }
        Ok((text, warnings))
    }

    fn write_incomplete(&self, warnings: &mut String) {
        for (reason, count) in &self.incomplete {
            writeln!(
                warnings,
                "Incomplete allocation measurement ({count}): {reason}"
            )
            .unwrap();
        }
    }

    fn enter_child(&mut self, key: Key, size: usize, parent: NodeKind) {
        let parent_id = match parent {
            // Shared pointees are attributed directly to the synthetic root.
            NodeKind::Root | NodeKind::Shared => 0,
            NodeKind::Inline | NodeKind::Unique => {
                let frame = self.frames.last_mut().unwrap();
                if matches!(parent, NodeKind::Inline) {
                    add_size(&mut frame.children, size, &mut self.overflowed);
                }
                frame.node
            }
        };
        let next = self.nodes.len();
        let node = match self.nodes[parent_id].children.entry(key) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                entry.insert(next);
                self.nodes.push(TreeNode::default());
                next
            }
        };
        self.frames.push(VisitFrame {
            node,
            declared: size,
            children: 0,
        });
    }

    fn exit_child(&mut self) {
        let VisitFrame {
            node,
            declared,
            children,
        } = self.frames.pop().unwrap();
        let data = &mut self.nodes[node];
        let own_size = declared.saturating_sub(children);
        if children > declared {
            self.has_warnings = true;
            data.warn(declared, children);
        }
        add_size(&mut data.own_size, own_size, &mut self.overflowed);
        add_size(&mut self.total_size, own_size, &mut self.overflowed);
    }
}

fn add_size(total: &mut usize, size: usize, overflowed: &mut bool) {
    match total.checked_add(size) {
        Some(value) => *total = value,
        None => *overflowed = true,
    }
}

impl VisitorImpl for FlameGraphBuilder {
    fn enter_inline_impl(&mut self, name: Key, size: usize, parent: NodeKind) {
        self.enter_child(name, size, parent);
    }

    fn enter_unique_impl(&mut self, name: Key, size: usize, parent: NodeKind) {
        self.enter_child(name, size, parent);
    }

    fn enter_shared_impl(
        &mut self,
        name: Key,
        size: usize,
        ptr: *const (),
        parent: NodeKind,
    ) -> bool {
        self.enter_child(name, size, parent);
        if self.visited_shared.insert(VisitedSharedPointer(ptr)) {
            true
        } else {
            self.exit_child();
            false
        }
    }

    fn mark_incomplete_impl(&mut self, reason: &'static str) {
        add_size(
            self.incomplete.entry(reason).or_default(),
            1,
            &mut self.overflowed,
        );
    }

    fn size_overflow_impl(&mut self) {
        self.overflowed = true;
    }

    fn exit_inline_impl(&mut self) {
        self.exit_child();
    }

    fn exit_unique_impl(&mut self) {
        self.exit_child();
    }

    fn exit_shared_impl(&mut self) {
        self.exit_child();
    }

    fn exit_root_impl(&mut self) {
        assert!(self.frames.is_empty());
        self.entered_root_visitor = false;
    }
}

#[cfg(test)]
mod tests {
    use crate::FlameGraph;
    use crate::flamegraph::FlameGraphBuilder;
    use crate::key::Key;

    #[test]
    fn test_empty() {
        let mut fg = FlameGraphBuilder::default();
        fg.root_visitor().exit();
        let output = fg.finish();
        assert_eq!("", output.flamegraph().write());
        assert_eq!("", output.warnings_str());
    }

    #[test]
    fn test_simple() {
        let mut fg = FlameGraphBuilder::default();
        fg.root_visitor().visit_simple(Key::new("a"), 10);
        let output = fg.finish();
        assert_eq!("a 10\n", output.flamegraph().write());
        assert_eq!("", output.warnings_str());
    }

    #[test]
    fn test_unique() {
        let mut fg = FlameGraphBuilder::default();
        let mut visitor = fg.root_visitor();
        let mut s = visitor.enter(Key::new("Struct"), 10);
        s.visit_simple(Key::new("a"), 3);
        let mut un = s.enter_unique(Key::new("p"), 6);
        un.visit_simple(Key::new("x"), 13);
        un.exit();
        s.exit();
        visitor.exit();

        let output = fg.finish();

        assert_eq!(
            "\
                Struct 1\n\
                Struct;a 3\n\
                Struct;p 6\n\
                Struct;p;x 13\n\
            ",
            output.flamegraph().write(),
        );
    }

    #[test]
    fn test_shared() {
        let p = 10;

        let mut fg = FlameGraphBuilder::default();
        let mut visitor = fg.root_visitor();

        for _ in 0..2 {
            let mut s = visitor.enter(Key::new("Struct"), 10);
            s.visit_simple(Key::new("a"), 3);
            {
                let sh = s.enter_shared(Key::new("p"), 6, &p as *const i32 as *const ());
                if let Some(mut sh) = sh {
                    sh.visit_simple(Key::new("Shared"), 13);
                    sh.exit();
                }
            }
            s.exit();
        }

        visitor.exit();

        let output = fg.finish();

        assert_eq!(
            "\
            Shared 13\n\
            Struct 2\n\
            Struct;a 6\n\
            Struct;p 12\n\
        ",
            output.flamegraph().write(),
        );
    }

    #[test]
    fn test_inline_children_too_large() {
        let mut fg = FlameGraphBuilder::default();
        let mut visitor = fg.root_visitor();
        let mut child_visitor = visitor.enter(Key::new("a"), 10);
        child_visitor.visit_simple(Key::new("b"), 13);
        child_visitor.exit();
        visitor.exit();
        let output = fg.finish();
        assert_eq!("a;b 13\n", output.flamegraph().write());
        assert_eq!(
            "Incorrect size declaration for node `a`, size of self: 10, size of inline children: 13\n",
            output.warnings()
        );
    }

    #[test]
    fn test_flamegraph_add() {
        let mut a = FlameGraph::default();

        let mut b_1 = FlameGraph::default();
        b_1.add_self(10);

        let mut b = FlameGraph::default();
        b.add_child(Key::new("x"), b_1);

        a.add(b);
        assert_eq!(10, a.total_size());
    }

    #[test]
    fn mixed_kinds_and_per_occurrence_warnings() {
        fn collect() -> FlameGraphBuilder {
            let mut builder = FlameGraphBuilder::default();
            let mut root = builder.root_visitor();
            let key = Key::new("slot");
            let value = Key::new("value");
            root.enter(key.clone(), 8).visit_simple(value.clone(), 8);
            root.enter_unique(key.clone(), 8)
                .visit_simple(value.clone(), 4);
            root.enter(key.clone(), 8).visit_simple(value, 16);
            root.visit_simple(key, 8);
            drop(root);
            builder
        }
        let output = collect().finish();
        assert_eq!(44, output.flamegraph().total_size());
        assert_eq!("slot 16\nslot;value 28\n", output.flamegraph().write());
        assert_eq!(
            "Incorrect size declaration for node `slot`, size of self: 8, size of inline children: 16\n",
            output.warnings_str()
        );
        let (text, warnings) = collect().try_finish_and_write_flame_graph().unwrap();
        assert_eq!(output.flamegraph().write(), text);
        assert_eq!(output.warnings_str(), warnings);
    }

    #[test]
    fn unsigned_sizes_checked_at_both_boundaries() {
        let large = (isize::MAX as usize) + 1;
        let mut builder = FlameGraphBuilder::default();
        builder
            .root_visitor()
            .visit_simple(Key::new("large"), large);
        let output = builder.finish();
        assert_eq!(format!("large {large}\n"), output.flamegraph().write());
        assert!(output.warnings_str().is_empty());

        let mut builder = FlameGraphBuilder::default();
        {
            let mut root = builder.root_visitor();
            let mut tiny = root.enter(Key::new("tiny"), 0);
            tiny.visit_simple(Key::new("a"), large / 2);
            tiny.visit_simple(Key::new("b"), large / 2);
        }
        let output = builder.finish();
        assert_eq!(large, output.flamegraph().total_size());
        assert!(
            output
                .warnings_str()
                .contains(&format!("inline children: {large}"))
        );

        let mut builder = FlameGraphBuilder::default();
        {
            let mut root = builder.root_visitor();
            root.visit_simple(Key::new("max"), usize::MAX);
            root.visit_simple(Key::new("overflow"), 1);
        }
        assert!(builder.try_finish_and_write_flame_graph().is_err());

        let mut graph = FlameGraph::default();
        graph.add_self(usize::MAX);
        assert!(graph.try_add_self(1).is_err());
        let mut one = FlameGraph::default();
        one.add_self(1);
        assert!(graph.try_add(one.clone()).is_err());
        assert!(graph.try_add_child(Key::new("overflow"), one).is_err());
        assert_eq!(usize::MAX, graph.total_size());
    }

    #[test]
    fn folded_labels_and_unnamed_root_survive_consumer() {
        let mut graph = FlameGraph::default();
        graph.add_self(8);
        for (label, expected) in [
            ("[u8; 4]", "[u8%3B 4]"),
            ("first 99\nsecond\r", "first 99%0Asecond%0D"),
            ("object 99", "object%2099"),
            ("#comment", "%23comment"),
            ("", "%"),
            ("%root", "%25root"),
            (" edge ", "%20edge%20"),
        ] {
            graph.add_child(Key::new(label), {
                let mut child = FlameGraph::default();
                child.add_self(1);
                child
            });
            assert!(
                graph
                    .write()
                    .lines()
                    .any(|line| line == format!("{expected} 1"))
            );
        }
        let folded = graph.write();
        let bytes: usize = folded
            .lines()
            .map(|line| {
                let (stack, bytes) = line.rsplit_once(' ').unwrap();
                assert!(!stack.contains(';'));
                bytes.parse::<usize>().unwrap()
            })
            .sum();
        assert_eq!(graph.total_size(), bytes);
        assert!(folded.lines().any(|line| line == "%root 8"));

        let svg = crate::golden::render_svg(&folded).expect("nonempty");
        for expected in [
            "[u8%3B 4]",
            "first 99%0Asecond%0D",
            "object%2099",
            "%23comment",
            "%root",
        ] {
            assert!(svg.contains(expected), "{expected}: {svg}");
        }
    }

    #[test]
    fn deep_builder_uses_iterative_finalization_on_small_stack() {
        use crate::visitor::{NodeKind, VisitorImpl};

        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                fn build() -> FlameGraphBuilder {
                    let mut builder = FlameGraphBuilder::default();
                    // Emulate a nested custom visitor without recursing in the fixture.
                    builder.entered_root_visitor = true;
                    builder.enter_inline_impl(Key::new("root"), 1, NodeKind::Root);
                    for _ in 0..12_000 {
                        builder.enter_inline_impl(Key::new("branch"), 1, NodeKind::Inline);
                    }
                    for _ in 0..=12_000 {
                        builder.exit_inline_impl();
                    }
                    builder.exit_root_impl();
                    builder
                }
                let output = build().finish();
                let (folded, warnings) = build().try_finish_and_write_flame_graph().unwrap();
                assert_eq!(1, output.flamegraph().total_size());
                assert_eq!(12_000, folded.matches(';').count());
                assert_eq!(folded, output.flamegraph().write());
                assert!(warnings.is_empty());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn deep_graph_operations_on_small_stack() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut graph = FlameGraph::default();
                graph.add_self(2);
                for _ in 0..12_000 {
                    let mut next = FlameGraph::default();
                    next.add_child(Key::new("frame"), graph);
                    graph = next;
                }
                let copy = graph.clone();
                graph.add(copy);
                assert_eq!(4, graph.total_size());
                let folded = graph.write();
                assert_eq!(1, folded.lines().count());
                assert_eq!(12_000, folded.split(';').count());
                assert!(folded.ends_with(" 4\n"));
                assert!(format!("{graph:?}").contains("total_size: 4"));
                drop(graph);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
