//! Grouping the import graph into communities, deterministically.
//!
//! # Why label propagation and not Louvain
//!
//! The output of this is a *colouring* on a diagram, not a statistic. Louvain's modularity
//! bookkeeping would buy a better number at the price of a resolution parameter nobody could
//! justify picking, and the number is not what is consumed. Asynchronous label propagation is
//! a hundred lines, has no tunable beyond the iteration cap, and its one real weakness —
//! output that wobbles between runs — is exactly what the determinism rules below remove.
//!
//! # The determinism story, because it is the whole value
//!
//! A grouping that renumbers itself between two identical requests is worse than no grouping:
//! the colours would move while the code stood still, and a user would read meaning into the
//! movement. So every source of accidental order is closed off:
//!
//! 1. The node index space is a sorted `BTreeSet`, so indices are byte-lexicographic path
//!    order.
//! 2. Adjacency is sorted and deduplicated, and self-edges are dropped.
//! 3. No hash container is read in iteration order anywhere here. Label counting uses a
//!    `Vec<u32>` scratch buffer indexed by label, so there is no map iteration at all.
//! 4. Update order is `0..n`, in place.
//! 5. Ties break on the smallest label, which is the smallest index, which is the
//!    lexicographically smallest path.
//! 6. Termination is guaranteed by the cap, and whether convergence was reached is reported
//!    rather than assumed — an approximate grouping has to be able to say so.
//! 7. Community ids are canonically renumbered at the end, by smallest member index, so the
//!    ids do not inherit the input's accidental numbering.

use std::collections::{BTreeMap, BTreeSet};

/// Passes before the loop gives up and reports `converged: false`.
///
/// Not a tunable. Asynchronous propagation over a fixed order settles in a handful of passes on
/// every real import graph; the cap exists so a pathological one cannot spin, and the honest
/// consequence of hitting it is a grouping labelled approximate rather than a longer wait.
pub const MAX_ITERATIONS: u32 = 20;

/// A partition of the nodes an edge list mentions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Communities {
    /// Community id per node, indexed as [`Communities::nodes`].
    pub of: Vec<u32>,
    /// Node paths, sorted. The canonical index space.
    pub nodes: Vec<String>,
    /// Members per community, each sorted ascending; communities ordered by their smallest
    /// member index.
    pub members: Vec<Vec<usize>>,
    /// Passes performed.
    pub iterations: u32,
    /// A pass changed no label, so the partition is settled. `false` means the cap stopped the
    /// loop and the grouping is approximate — which the caller is expected to say out loud.
    pub converged: bool,
}

impl Communities {
    /// The community id of a path, if it is in the graph at all.
    #[must_use]
    pub fn id_of(&self, path: &str) -> Option<u32> {
        let i = self.nodes.binary_search_by(|n| n.as_str().cmp(path)).ok()?;
        self.of.get(i).copied()
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.members.len()
    }
}

/// Partition the nodes of `edges` into communities.
///
/// Edges are treated as **undirected** for clustering: an import is a relationship between two
/// files, and which way it points says nothing about which group they belong to.
#[must_use]
pub fn detect(edges: &[(String, String)]) -> Communities {
    detect_bounded(edges, MAX_ITERATIONS)
}

/// [`detect`] with the cap as a parameter, so the cap's own behaviour is testable.
///
/// Private: `MAX_ITERATIONS` is not a knob callers get, and a public form would invite one.
fn detect_bounded(edges: &[(String, String)], max_iterations: u32) -> Communities {
    // Both endpoints of every edge, including an endpoint whose only edge is a self-edge: the
    // file exists and belongs in a community of its own, which is a different answer from
    // being absent.
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for (from, to) in edges {
        names.insert(from.as_str());
        names.insert(to.as_str());
    }
    let nodes: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
    if nodes.is_empty() {
        return Communities {
            converged: true,
            ..Communities::default()
        };
    }

    let index: BTreeMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let n = nodes.len();

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (from, to) in edges {
        // Defensive: `edges_from` already drops self-edges, but this function is also called
        // with edge lists assembled elsewhere and a self-edge would make a node vote for
        // itself, which is not a signal.
        if from == to {
            continue;
        }
        let (Some(&a), Some(&b)) = (index.get(from.as_str()), index.get(to.as_str())) else {
            continue;
        };
        adj[a].push(b);
        adj[b].push(a);
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    let mut label: Vec<usize> = (0..n).collect();
    // Indexed by label, which is a node index, so `n` entries is always enough. Allocated once
    // and cleared per node, so the loop allocates nothing.
    let mut counts: Vec<u32> = vec![0; n];
    let mut iterations = 0u32;
    let mut converged = false;

    while iterations < max_iterations {
        iterations += 1;
        let mut changed = false;
        for i in 0..n {
            if adj[i].is_empty() {
                continue;
            }
            for &j in &adj[i] {
                counts[label[j]] += 1;
            }
            // Scanning upward with a strictly-greater test gives the smallest winning label
            // for free, which is the tie-break rule.
            let mut best = label[i];
            let mut best_count = 0u32;
            for &j in &adj[i] {
                let candidate = label[j];
                if counts[candidate] > best_count {
                    best_count = counts[candidate];
                    best = candidate;
                } else if counts[candidate] == best_count && candidate < best {
                    best = candidate;
                }
            }
            for &j in &adj[i] {
                counts[label[j]] = 0;
            }
            if best != label[i] {
                label[i] = best;
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }

    // Canonical relabelling. Internal labels are node indices and therefore depend on the
    // input's accidental numbering; sorting by smallest member and renumbering `0..k` means two
    // runs over the same graph produce byte-identical ids.
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, l) in label.iter().enumerate() {
        grouped.entry(*l).or_default().push(i);
    }
    let mut members: Vec<Vec<usize>> = grouped.into_values().collect();
    members.sort_by_key(|m| m[0]);

    let mut of = vec![0u32; n];
    for (cid, group) in members.iter().enumerate() {
        let cid = u32::try_from(cid).unwrap_or(u32::MAX);
        for &i in group {
            of[i] = cid;
        }
    }

    Communities {
        of,
        nodes,
        members,
        iterations,
        converged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    /// Community membership as sorted path groups, which is what a caller actually compares.
    fn groups(c: &Communities) -> Vec<Vec<String>> {
        c.members
            .iter()
            .map(|m| m.iter().map(|i| c.nodes[*i].clone()).collect())
            .collect()
    }

    #[test]
    fn an_empty_graph_is_an_empty_partition_and_not_an_error() {
        let c = detect(&[]);
        assert!(c.nodes.is_empty());
        assert!(c.members.is_empty());
        assert_eq!(c.iterations, 0);
        assert!(c.converged);
        assert_eq!(c.count(), 0);
    }

    #[test]
    fn a_single_node_with_only_a_self_edge_is_one_singleton() {
        // The self-edge is dropped, but the node is still in the graph. "Present and alone" and
        // "absent" are different answers and the second would lose a file from the map.
        let c = detect(&edges(&[("a.rs", "a.rs")]));
        assert_eq!(c.nodes, vec!["a.rs"]);
        assert_eq!(groups(&c), vec![vec!["a.rs".to_owned()]]);
        assert!(c.converged);
    }

    #[test]
    fn disconnected_components_each_get_their_own_community() {
        let c = detect(&edges(&[("a.rs", "b.rs"), ("y.rs", "z.rs")]));
        assert_eq!(
            groups(&c),
            vec![
                vec!["a.rs".to_owned(), "b.rs".to_owned()],
                vec!["y.rs".to_owned(), "z.rs".to_owned()],
            ]
        );
        assert!(c.converged);
    }

    #[test]
    fn isolated_nodes_stay_singletons() {
        // Four nodes, two edges, no path between the pairs — plus one node reachable only by
        // its own self-edge, which is the isolated case in its purest form.
        let c = detect(&edges(&[("a", "b"), ("c", "d"), ("e", "e")]));
        assert_eq!(c.count(), 3);
        assert_eq!(
            groups(&c),
            vec![
                vec!["a".to_owned(), "b".to_owned()],
                vec!["c".to_owned(), "d".to_owned()],
                vec!["e".to_owned()],
            ]
        );
    }

    #[test]
    fn a_cycle_is_one_community() {
        let c = detect(&edges(&[("a", "b"), ("b", "c"), ("c", "a")]));
        assert_eq!(c.count(), 1);
        assert_eq!(c.members[0].len(), 3);
        assert!(c.converged);
        assert!(c.iterations <= 3, "converged in {} passes", c.iterations);
    }

    #[test]
    fn a_star_is_one_community() {
        let hub = "src/hub.rs";
        let pairs: Vec<(String, String)> = (0..6)
            .map(|i| (hub.to_owned(), format!("src/leaf{i}.rs")))
            .collect();
        let c = detect(&pairs);
        assert_eq!(c.count(), 1, "{:?}", groups(&c));
        assert_eq!(c.members[0].len(), 7);
        assert!(c.converged);
    }

    #[test]
    fn two_cliques_joined_by_one_edge_partition_stably() {
        // The partition itself is a presentation choice — one community or two are both
        // defensible readings of a bridge. The requirement is that it does not change between
        // runs, so that is what is asserted.
        let mut pairs = Vec::new();
        for a in 0..4 {
            for b in (a + 1)..4 {
                pairs.push((format!("left/{a}.rs"), format!("left/{b}.rs")));
            }
        }
        for a in 0..4 {
            for b in (a + 1)..4 {
                pairs.push((format!("right/{a}.rs"), format!("right/{b}.rs")));
            }
        }
        pairs.push(("left/0.rs".to_owned(), "right/0.rs".to_owned()));

        let first = detect(&pairs);
        assert!(
            first.count() == 1 || first.count() == 2,
            "a bridged pair of cliques is one or two groups, got {}",
            first.count()
        );
        for _ in 0..9 {
            assert_eq!(detect(&pairs), first, "the partition must not wobble");
        }
    }

    #[test]
    fn ten_consecutive_runs_assign_identically() {
        let pairs = edges(&[
            ("src/a.rs", "src/b.rs"),
            ("src/b.rs", "src/c.rs"),
            ("src/c.rs", "src/a.rs"),
            ("web/x.ts", "web/y.ts"),
            ("web/y.ts", "web/z.ts"),
            ("src/a.rs", "web/x.ts"),
        ]);
        let first = detect(&pairs);
        for _ in 0..10 {
            assert_eq!(detect(&pairs), first);
        }
    }

    #[test]
    fn canonical_ids_survive_input_reordering() {
        // The one property that makes a colour mean something across two requests: the edge
        // list arrives in whatever order SQL produced it, and the ids must not follow.
        let forward = edges(&[
            ("a/1.rs", "a/2.rs"),
            ("a/2.rs", "a/3.rs"),
            ("b/1.rs", "b/2.rs"),
            ("c/1.rs", "c/2.rs"),
        ]);
        let mut reversed = forward.clone();
        reversed.reverse();
        let mut flipped: Vec<(String, String)> = forward
            .iter()
            .map(|(a, b)| (b.clone(), a.clone()))
            .collect();
        flipped.rotate_left(2);

        let a = detect(&forward);
        let b = detect(&reversed);
        let c = detect(&flipped);
        assert_eq!(a.nodes, b.nodes);
        assert_eq!(a.of, b.of, "reordering the input moved the ids");
        assert_eq!(a.of, c.of, "reversing edge direction moved the ids");
        assert_eq!(a.members, c.members);
    }

    #[test]
    fn the_first_community_is_the_one_holding_the_first_node() {
        let c = detect(&edges(&[
            ("z/last.rs", "z/other.rs"),
            ("a/first.rs", "a/next.rs"),
        ]));
        assert_eq!(c.nodes[0], "a/first.rs");
        assert_eq!(c.of[0], 0, "ids are renumbered by smallest member index");
        assert_eq!(c.id_of("a/first.rs"), Some(0));
        assert_eq!(c.id_of("z/last.rs"), Some(1));
        assert_eq!(c.id_of("nothing.rs"), None);
    }

    #[test]
    fn hitting_the_cap_reports_an_unconverged_grouping() {
        // Driven through the cap directly rather than hunting for a pathological graph: the
        // behaviour under test is "the loop stopped because it ran out of passes", and a cap of
        // one pass over a graph that needs two reaches it exactly.
        let pairs = edges(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")]);
        let capped = detect_bounded(&pairs, 1);
        assert_eq!(capped.iterations, 1);
        assert!(
            !capped.converged,
            "a grouping that ran out of passes must say so"
        );
        // The same graph, given its passes, settles.
        let full = detect(&pairs);
        assert!(full.converged);
        assert!(full.iterations > 1);
    }

    #[test]
    fn every_node_lands_in_exactly_one_community() {
        let pairs = edges(&[("a", "b"), ("b", "c"), ("d", "e"), ("f", "f")]);
        let c = detect(&pairs);
        let mut seen: Vec<usize> = c.members.iter().flatten().copied().collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..c.nodes.len()).collect::<Vec<_>>());
        for (i, cid) in c.of.iter().enumerate() {
            assert!(c.members[*cid as usize].contains(&i));
        }
    }

    #[test]
    fn an_edge_naming_a_node_twice_does_not_inflate_the_graph() {
        let c = detect(&edges(&[("a", "b"), ("a", "b"), ("b", "a")]));
        assert_eq!(c.nodes.len(), 2);
        assert_eq!(c.count(), 1);
    }
}
