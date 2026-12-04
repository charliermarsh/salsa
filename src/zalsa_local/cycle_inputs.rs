//! Reuse the exact list selected when flattening a provisional dependency.
//!
//! The outer head publishes a contiguous list for the next iteration. A
//! participant can keep that list alongside the reads it made before and
//! after inheriting it. Each memo still verifies its own dependencies in order.
//!
//! If A reads x and then B, and B's flattened inputs are [y, x, z], A must
//! validate [x, y, z]. Store x locally and skip its position in B's immutable
//! list. A still contains *every* input of B. When a third query reads A and B,
//! it only has to incorporate their common list once.
//!
//! Snapshots contain keys, never memo pointers or other snapshots. Replacing a
//! provisional memo, even on another thread, cannot change an earlier reader.

use std::sync::OnceLock;

use hashbrown::HashTable;

use super::{
    OriginAndExtra, PackedQueryEdge, QueryEdge, QueryEdgesData, QueryOriginRef, QueryRevisionsExtra,
};
use crate::hash::{self, FxHashMap, FxIndexSet};
use crate::sync::Arc;

/// A contiguous list with unique inputs in first-read order. Build its lookup
/// table only when another participant needs to check for a duplicate.
struct Inputs {
    edges: Box<[PackedQueryEdge]>,
    positions: OnceLock<HashTable<u32>>,
}

impl Inputs {
    fn position(&self, edge: QueryEdge) -> Option<u32> {
        let positions = self.positions.get_or_init(|| {
            let mut table = HashTable::with_capacity(self.edges.len());
            let hash_at = |&i: &u32| hash::hash(&self.edges[i as usize].edge());
            for i in 0..self.edges.len() as u32 {
                table.insert_unique(hash_at(&i), i, hash_at);
            }
            table
        });
        positions
            .find(hash::hash(&edge), |&i| {
                self.edges[i as usize].edge() == edge
            })
            .copied()
    }
}

pub(super) struct Snapshot {
    inputs: Arc<Inputs>,
    // Read local[..split], then the inherited list, then local[split..].
    local: Box<[PackedQueryEdge]>,
    split: usize,
    // Each omitted input already appeared in the prefix. Store its position
    // minus the number of earlier omissions (its rank among retained inputs).
    skipped: Box<[u32]>,
}

impl Snapshot {
    fn new(edges: Box<[PackedQueryEdge]>) -> Self {
        Self {
            inputs: Arc::new(Inputs {
                edges,
                positions: OnceLock::new(),
            }),
            local: Box::default(),
            split: 0,
            skipped: Box::default(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.local.len() + self.inputs.edges.len() - self.skipped.len()
    }

    pub(super) fn edge(&self, index: usize) -> QueryEdge {
        if index < self.split {
            return self.local[index].edge();
        }
        let offset = index - self.split;
        let inherited = self.inputs.edges.len() - self.skipped.len();
        if offset >= inherited {
            return self.local[index - inherited].edge();
        }
        let skipped = self
            .skipped
            .partition_point(|&rank| rank as usize <= offset);
        self.inputs.edges[offset + skipped].edge()
    }

    /// Visit contiguous slices during deep verification, including the common
    /// case of a single, unmodified inherited list.
    pub(super) fn try_for_each<E>(
        &self,
        mut visit: impl FnMut(&[PackedQueryEdge]) -> Result<(), E>,
    ) -> Result<(), E> {
        let (before, after) = self.local.split_at(self.split);
        visit(before)?;
        let mut start = 0;
        for (i, &rank) in self.skipped.iter().enumerate() {
            let end = rank as usize + i;
            visit(&self.inputs.edges[start..end])?;
            start = end + 1;
        }
        visit(&self.inputs.edges[start..])?;
        visit(after)
    }

    #[cfg(any(test, feature = "salsa_unstable"))]
    pub(super) fn local_size(&self) -> usize {
        size_of_val(&*self.local) + size_of_val(&*self.skipped)
    }

    #[cfg(any(test, feature = "salsa_unstable"))]
    pub(super) fn shared_allocation(&self) -> (usize, usize) {
        let bytes = size_of::<Inputs>()
            + 2 * size_of::<usize>()
            + size_of_val(&*self.inputs.edges)
            + self
                .inputs
                .positions
                .get()
                .map_or(0, HashTable::allocation_size);
        (Arc::as_ptr(&self.inputs) as usize, bytes)
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) enum CycleRole {
    /// Publish a contiguous list for participants in the next iteration.
    Head,
    /// Keep a large inherited list and record reads on either side of it.
    #[default]
    Participant,
}

/// The ordered set under construction during one cycle completion. Expand
/// each distinct list at most once, even if many participants inherit it.
#[derive(Default)]
pub struct Flattened {
    local: FxIndexSet<QueryEdge>,
    inherited: Option<(Arc<Inputs>, usize)>,
    role: CycleRole,
    // Keep each allocation live while using its address as its identity.
    expanded: FxHashMap<*const Inputs, Arc<Inputs>>,
}

impl Flattened {
    pub(crate) fn begin(&mut self, role: CycleRole, additional: usize) {
        debug_assert!(
            self.local.is_empty() && self.inherited.is_none() && self.expanded.is_empty()
        );
        self.role = role;
        self.local.reserve(additional);
    }

    pub(crate) fn insert(&mut self, edge: QueryEdge) {
        if let Some((inputs, _)) = &self.inherited
            && inputs.position(edge).is_some()
        {
            return;
        }
        self.local.insert(edge);
    }

    pub(crate) fn inherit(&mut self, origin: QueryOriginRef<'_>) {
        let QueryEdgesData::Snapshot(snapshot) = origin.edges().data else {
            self.extend(origin.inputs().map(QueryEdge::input));
            return;
        };
        let (before, after) = snapshot.local.split_at(snapshot.split);
        for edge in before {
            self.insert(edge.edge());
        }
        // The prefix includes all the skipped inputs, so inserting the *whole*
        // list here gives exactly the original first-occurrence order.
        match &self.inherited {
            // A large prefix may already contain most of the inherited list.
            // Expanding then costs at most twice the work of reading the prefix
            // and avoids retaining a second list plus a large set of omissions.
            None if matches!(self.role, CycleRole::Participant)
                && self.local.len() < snapshot.inputs.edges.len().div_ceil(2) =>
            {
                self.inherited = Some((Arc::clone(&snapshot.inputs), self.local.len()));
            }
            Some((inputs, _)) if Arc::ptr_eq(inputs, &snapshot.inputs) => {}
            _ => {
                if let hashbrown::hash_map::Entry::Vacant(entry) =
                    self.expanded.entry(Arc::as_ptr(&snapshot.inputs))
                {
                    entry.insert(Arc::clone(&snapshot.inputs));
                    self.extend(snapshot.inputs.edges.iter().map(|e| e.edge()));
                }
            }
        }
        for edge in after {
            self.insert(edge.edge());
        }
    }

    fn extend(&mut self, inputs: impl Iterator<Item = QueryEdge>) {
        if self.inherited.is_some() {
            for input in inputs {
                self.insert(input);
            }
            return;
        }

        // Long runs of inputs often occur in the same order. Compare by index
        // to avoid hashing each input, resynchronizing on a mismatch.
        let mut expected_index = 0;
        for input in inputs {
            if self.local.get_index(expected_index) == Some(&input) {
                expected_index += 1;
            } else {
                let (index, _) = self.local.insert_full(input);
                expected_index = index + 1;
            }
        }
    }

    pub(crate) fn finish(&mut self, untracked: bool, extra: QueryRevisionsExtra) -> OriginAndExtra {
        let origin = if let Some((inputs, split)) = self.inherited.take() {
            if let Some(local) = pack(self.local.iter().copied()) {
                let mut skipped: Vec<_> = self.local[..split]
                    .iter()
                    .filter_map(|&edge| inputs.position(edge))
                    .collect();
                skipped.sort_unstable();
                for (i, index) in skipped.iter_mut().enumerate() {
                    *index -= i as u32;
                }
                OriginAndExtra::snapshot(
                    Snapshot {
                        inputs,
                        local,
                        split,
                        skipped: skipped.into_boxed_slice(),
                    },
                    untracked,
                    extra,
                )
            } else {
                // Outputs and wide inputs require an ordinary wide origin.
                // Suffix entries were checked against the inherited list on insert.
                let mut edges = Vec::with_capacity(inputs.edges.len() + self.local.len());
                edges.extend(self.local[..split].iter().copied());
                edges.extend(
                    inputs
                        .edges
                        .iter()
                        .map(|e| e.edge())
                        .filter(|e| !self.local.contains(e)),
                );
                edges.extend(self.local[split..].iter().copied());
                OriginAndExtra::from_query(edges.into_iter(), untracked, extra)
            }
        } else {
            // Keep small cycles in the single inline allocation.
            const MIN_INPUTS: usize = 256;
            let edges = self.local.iter().copied();
            if edges.len() >= MIN_INPUTS
                && let Some(packed) = pack(edges.clone())
            {
                OriginAndExtra::snapshot(Snapshot::new(packed), untracked, extra)
            } else {
                OriginAndExtra::from_query(edges, untracked, extra)
            }
        };
        crate::active_query::clear_input_outputs(&mut self.local);
        self.expanded.clear();
        origin
    }
}

fn pack(edges: impl Iterator<Item = QueryEdge>) -> Option<Box<[PackedQueryEdge]>> {
    edges.map(PackedQueryEdge::new).collect()
}
