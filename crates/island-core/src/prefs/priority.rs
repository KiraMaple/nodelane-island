use std::{collections::BTreeSet, fmt, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorityItem {
    pub id: Arc<str>,
    pub default: u8,
    pub override_priority: Option<u8>,
}

impl PriorityItem {
    pub fn effective(&self) -> u8 {
        self.override_priority.unwrap_or(self.default)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriorityError {
    InvalidIndex,
    InvalidOrder,
    DuplicatePlugin,
    NoSpace,
}

impl fmt::Display for PriorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidIndex => "Priority move index is outside the list",
            Self::InvalidOrder => "expected descending priorities in 0..=100",
            Self::DuplicatePlugin => "a plugin occurs more than once in Priority order",
            Self::NoSpace => "no contiguous interval can fit this move in 0..=100",
        })
    }
}

impl std::error::Error for PriorityError {}

/// Move `from` to final position `to` in descending effective Priority order.
/// Returns just the plugin ids and effective values that need writing.
pub fn reorder_priorities(
    items: &[PriorityItem],
    from: usize,
    to: usize,
) -> Result<Vec<(Arc<str>, u8)>, PriorityError> {
    let len = items.len();
    if from >= len || to >= len {
        return Err(PriorityError::InvalidIndex);
    }
    if items.iter().any(|p| p.default > 100 || p.effective() > 100)
        || items
            .windows(2)
            .any(|p| p[0].effective() < p[1].effective())
    {
        return Err(PriorityError::InvalidOrder);
    }
    let mut ids = BTreeSet::new();
    if items.iter().any(|p| !ids.insert(&p.id)) {
        return Err(PriorityError::DuplicatePlugin);
    }
    if from == to {
        return Ok(Vec::new());
    }
    let mut order: Vec<_> = items.iter().collect();
    let moved = order.remove(from);
    order.insert(to, moved);
    let at = |i: usize| order[i].effective();
    let value = if to == 0 {
        (at(1) < 100).then(|| (at(1) + 10).min(100))
    } else if to + 1 == len {
        (at(to - 1) > 0).then(|| at(to - 1).saturating_sub(10))
    } else {
        let (hi, lo) = (at(to - 1), at(to + 1));
        (hi - lo > 1).then(|| lo + (hi - lo) / 2)
    };
    if let Some(value) = value {
        return Ok(vec![(items[from].id.clone(), value)]);
    }

    // The two exterior neighbors stay fixed. Search by width, including intervals
    // on both sides of the insertion; a dense run on one side need not be rewritten.
    for width in 2..=len.min(101) {
        for start in (to + 1).saturating_sub(width)..=to.min(len - width) {
            let end = start + width;
            let hi: i16 = if start == 0 {
                101
            } else {
                at(start - 1).into()
            };
            let lo: i16 = if end == len { -1 } else { at(end).into() };
            let step = ((hi - lo) / (width as i16 + 1)).min(10);
            if step < 1 {
                continue;
            }
            let first = if end == len && (to + 1 == len || start > 0) {
                step * (width as i16 - 1)
            } else if start == 0 {
                100
            } else {
                hi - step
            };
            return Ok((start..end)
                .filter_map(|i| {
                    let value = (first - step * (i - start) as i16) as u8;
                    (at(i) != value).then(|| (order[i].id.clone(), value))
                })
                .collect());
        }
    }
    Err(PriorityError::NoSpace)
}
