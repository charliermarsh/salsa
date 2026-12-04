//! Cycle participants often read the same inputs in slightly different orders.
//! Store long matching runs as ranges of a single immutable list. Each memo still
//! iterates its own flattened dependencies in exactly their original order.

use std::ops::Range;
use std::sync::{Arc, Weak};

use super::{PackedQueryEdge, QueryEdge};
use crate::hash::FxIndexSet;

/// Keep only the most recent large list as a candidate. The weak reference does
/// not keep its buffer alive after the last memo using it is dropped.
#[derive(Default)]
pub(crate) struct CycleEdgeCache {
    base: Weak<Vec<PackedQueryEdge>>,
}

pub(super) struct SharedEdges {
    base: Arc<Vec<PackedQueryEdge>>,
    parts: Box<[Part]>,
    len: u32,
}

enum Part {
    Shared(Range<usize>),
    Local(Box<[PackedQueryEdge]>),
}

impl Part {
    fn slice<'a>(&'a self, base: &'a [PackedQueryEdge]) -> &'a [PackedQueryEdge] {
        match self {
            Self::Shared(range) => &base[range.clone()],
            Self::Local(edges) => edges,
        }
    }
}

impl CycleEdgeCache {
    pub(super) fn store(&mut self, edges: &FxIndexSet<QueryEdge>) -> Option<SharedEdges> {
        // Small lists are cheaper to keep inline with the revision data.
        if edges.len() < 256 {
            return None;
        }
        let len = u32::try_from(edges.len()).ok()?;
        if let Some(base) = self.base.upgrade()
            && let Some(parts) = matching_parts(&base, edges)
        {
            return Some(SharedEdges { base, parts, len });
        }

        // Wide edges (including outputs) keep the ordinary inline representation.
        let mut packed = Vec::with_capacity(edges.len());
        for &edge in edges {
            packed.push(PackedQueryEdge::new(edge)?);
        }
        let base = Arc::new(packed);
        self.base = Arc::downgrade(&base);
        Some(SharedEdges {
            base,
            parts: Box::new([Part::Shared(0..edges.len())]),
            len,
        })
    }
}

/// Find matching runs by looking up each run's first edge in the already built
/// ordered set. Equality includes the generation, even when two keys hash alike.
fn matching_parts(base: &[PackedQueryEdge], edges: &FxIndexSet<QueryEdge>) -> Option<Box<[Part]>> {
    // Avoid keeping a much larger allocation alive for a small slice of it.
    if base.len().div_ceil(2) > edges.len() || edges.len().div_ceil(2) > base.len() {
        return None;
    }

    let mut runs = Vec::new();
    let mut shared = 0;
    let mut i = 0;
    while i < base.len() {
        let Some(start) = edges.get_index_of(&base[i].edge()) else {
            i += 1;
            continue;
        };
        let first = i;
        i += 1;
        while i < base.len() && edges.get_index(start + (i - first)) == Some(&base[i].edge()) {
            i += 1;
        }
        // A run must save enough space to pay for the range and a possible
        // adjacent local slice. Bound the sorting and allocation costs when
        // two queries read the same inputs in very different orders.
        if i - first >= 16 {
            if runs.len() == 32 {
                return None;
            }
            runs.push((start, first..i));
            shared += i - first;
        }
    }
    if shared < edges.len().div_ceil(2) {
        return None;
    }

    // The runs cannot overlap because both lists contain unique edges. Emit them
    // in this query's order and copy just the gaps between them.
    runs.sort_unstable_by_key(|(start, _)| *start);
    let local = |range: Range<usize>| {
        edges[range]
            .iter()
            .copied()
            .map(PackedQueryEdge::new)
            .collect::<Option<Box<[_]>>>()
            .map(Part::Local)
    };
    let mut parts = Vec::with_capacity(2 * runs.len() + 1);
    let mut next = 0;
    for (start, range) in runs {
        if next < start {
            parts.push(local(next..start)?);
        }
        next = start + range.len();
        parts.push(Part::Shared(range));
    }
    if next < edges.len() {
        parts.push(local(next..edges.len())?);
    }
    Some(parts.into_boxed_slice())
}

impl SharedEdges {
    #[cfg(feature = "accumulator")]
    pub(super) const fn len(&self) -> usize {
        self.len as usize
    }

    fn part(&self, index: u32) -> &[PackedQueryEdge] {
        self.parts[index as usize].slice(&self.base)
    }

    pub(super) fn slices(&self) -> impl Iterator<Item = &[PackedQueryEdge]> {
        self.parts.iter().map(|part| part.slice(&self.base))
    }

    pub(super) fn iter(&self) -> Iter<'_> {
        let last = self.parts.len() as u32 - 1;
        Iter {
            edges: self,
            front: (0, 0),
            back: (last, self.part(last).len() as u32),
            remaining: self.len,
        }
    }

    #[cfg(any(test, feature = "salsa_unstable"))]
    pub(super) fn allocation_size(&self) -> usize {
        // Apportion the shared buffer among its owners for heap accounting.
        let shared = size_of::<Vec<PackedQueryEdge>>()
            + 2 * size_of::<usize>()
            + self.base.capacity() * size_of::<PackedQueryEdge>();
        let local: usize = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Shared(_) => 0,
                Part::Local(edges) => size_of_val(&**edges),
            })
            .sum();
        shared / Arc::strong_count(&self.base) + size_of_val(&*self.parts) + local
    }
}

pub(super) struct Iter<'a> {
    edges: &'a SharedEdges,
    // Part index and offset within that part. The back offset is exclusive.
    front: (u32, u32),
    back: (u32, u32),
    remaining: u32,
}

impl Iter<'_> {
    pub(super) fn len(&self) -> usize {
        self.remaining as usize
    }

    pub(super) fn next(&mut self) -> Option<QueryEdge> {
        if self.remaining == 0 {
            return None;
        }
        let (part, offset) = &mut self.front;
        let slice = self.edges.part(*part);
        let edge = slice[*offset as usize];
        *offset += 1;
        if *offset as usize == slice.len() {
            *part += 1;
            *offset = 0;
        }
        self.remaining -= 1;
        Some(edge.edge())
    }

    pub(super) fn next_back(&mut self) -> Option<QueryEdge> {
        if self.remaining == 0 {
            return None;
        }
        let (part, offset) = &mut self.back;
        if *offset == 0 {
            *part -= 1;
            *offset = self.edges.part(*part).len() as u32;
        }
        *offset -= 1;
        self.remaining -= 1;
        Some(self.edges.part(*part)[*offset as usize].edge())
    }
}
