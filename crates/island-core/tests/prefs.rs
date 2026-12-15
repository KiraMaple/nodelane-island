use island_core::prefs::{PriorityError, PriorityItem, reorder_priorities};
use std::sync::Arc;

fn items(values: &[u8]) -> Vec<PriorityItem> {
    values
        .iter()
        .enumerate()
        .map(|(i, &p)| PriorityItem {
            id: i.to_string().into(),
            default: p,
            override_priority: None,
        })
        .collect()
}

fn change(values: &[u8], from: usize, to: usize) -> Vec<(Arc<str>, u8)> {
    reorder_priorities(&items(values), from, to).unwrap()
}

#[test]
fn a_free_gap_writes_only_the_dragged_plugin_using_effective_values() {
    assert_eq!(change(&[90, 78, 3], 2, 1), [("2".into(), 84)]);
    assert_eq!(change(&[90, 78, 3], 0, 1), [("0".into(), 40)]);
    assert_eq!(change(&[100, 98, 3], 2, 1), [("2".into(), 99)]);
    for (old, expected) in [(0, 10), (82, 92), (90, 100), (99, 100)] {
        assert_eq!(change(&[old, 0], 1, 0), [("1".into(), expected)]);
    }
    for (old, expected) in [(1, 0), (10, 0), (18, 8), (100, 90)] {
        assert_eq!(change(&[100, old], 0, 1), [("0".into(), expected)]);
    }
    let mut plugins = items(&[1, 95, 100]);
    for (p, value) in plugins.iter_mut().zip([81, 72, 25]) {
        p.override_priority = Some(value);
    }
    assert_eq!(
        reorder_priorities(&plugins, 2, 1).unwrap(),
        [("2".into(), 76)]
    );
}

#[test]
fn saturated_edges_only_rewrite_the_squeezed_neighbors() {
    assert_eq!(
        change(&[100, 100, 65, 40], 3, 0),
        [("3".into(), 100), ("0".into(), 91), ("1".into(), 82)]
    );
    assert_eq!(
        change(&[75, 40, 0, 0], 0, 3),
        [("2".into(), 20), ("3".into(), 10), ("0".into(), 0)]
    );
    // An equal pair near an edge can require expanding on the opposite side.
    assert_eq!(
        change(&[100, 100, 70, 0], 3, 1),
        [("3".into(), 90), ("1".into(), 80)]
    );
    assert_eq!(
        change(&[100, 30, 0, 0], 0, 2),
        [("2".into(), 20), ("0".into(), 10)]
    );
}

#[test]
fn impossible_and_invalid_moves_return_no_partial_changes() {
    assert_eq!(change(&[100], 0, 0), []);
    assert_eq!(change(&[50, 50, 50], 1, 1), []);
    assert_eq!(
        reorder_priorities(&[], 0, 0),
        Err(PriorityError::InvalidIndex)
    );
    assert_eq!(
        reorder_priorities(&items(&[0]), 0, 1),
        Err(PriorityError::InvalidIndex)
    );
    assert_eq!(
        reorder_priorities(&items(&[0]), 1, 0),
        Err(PriorityError::InvalidIndex)
    );
    for values in [&[0, 1][..], &[101, 0]] {
        assert_eq!(
            reorder_priorities(&items(values), 1, 0),
            Err(PriorityError::InvalidOrder)
        );
    }
    let mut duplicate = items(&[70, 10]);
    duplicate[1].id = duplicate[0].id.clone();
    assert_eq!(
        reorder_priorities(&duplicate, 0, 1),
        Err(PriorityError::DuplicatePlugin)
    );
    assert_eq!(
        reorder_priorities(&items(&[100; 102]), 101, 0),
        Err(PriorityError::NoSpace)
    );
    assert_eq!(
        reorder_priorities(&items(&[0; 102]), 0, 101),
        Err(PriorityError::NoSpace)
    );
    let patch = change(&[100; 101], 100, 0);
    assert_eq!(
        patch.len(),
        100,
        "the dragged plugin already has Priority 100"
    );
    assert_eq!(patch.last(), Some(&("99".into(), 0)));
    let mut many = [50; 110];
    many[0] = 100;
    assert_eq!(change(&many, 109, 1), [("109".into(), 75)]);
}

#[test]
fn every_short_dense_order_uses_a_smallest_feasible_contiguous_interval() {
    // Exhaust every ordered four-plugin list over boundary values and duplicate runs.
    let levels = [0, 1, 2, 49, 50, 51, 98, 99, 100];
    for (a, &first) in levels.iter().enumerate() {
        for (b, &second) in levels[..=a].iter().enumerate() {
            for (c, &third) in levels[..=b].iter().enumerate() {
                for &fourth in &levels[..=c] {
                    let input = [first, second, third, fourth];
                    for from in 0..4 {
                        for to in 0..4 {
                            if from != to {
                                check_interval(&input, from, to);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn check_interval(input: &[u8], from: usize, to: usize) {
    let mut order: Vec<_> = (0..input.len()).collect();
    let id = order.remove(from);
    order.insert(to, id);
    let old: Vec<_> = order.iter().map(|&i| input[i]).collect();
    let mut new = old.clone();
    let mut left = to;
    let mut right = to;
    for (id, value) in change(input, from, to) {
        let i = order
            .iter()
            .position(|&i| i == id.parse::<usize>().unwrap())
            .unwrap();
        assert_ne!(old[i], value, "redundant write");
        assert!(value <= 100);
        left = left.min(i);
        right = right.max(i);
        new[i] = value;
    }
    for i in 1..new.len() {
        if i >= left && i - 1 <= right {
            assert!(new[i - 1] > new[i], "{input:?} {from}->{to}: {new:?}");
        } else {
            assert!(new[i - 1] >= new[i]);
        }
    }
    // Count available integer slots with both exterior neighbors held fixed.
    // No strictly smaller interval containing the insertion can express this move.
    for l in 0..=to {
        for r in to..old.len() {
            if r - l >= right - left {
                continue;
            }
            let hi = l.checked_sub(1).map_or(101, |i| i16::from(old[i]));
            let lo = old.get(r + 1).map_or(-1, |&p| i16::from(p));
            assert!(
                hi - lo - 1 < (r - l + 1) as i16,
                "{input:?} {from}->{to}: {l}..={r} would suffice"
            );
        }
    }
}
