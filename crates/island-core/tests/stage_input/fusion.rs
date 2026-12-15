use super::*;

fn restored_pair(parked: Point, moving: Point) -> Host {
    let mut h = Host::new(false);
    for (name, point) in [("parked", parked), ("moving", moving)] {
        h.input(Input::Restore(group(&[name], point)));
        h.upsert(snapshot(name, 1));
    }
    h.ticks(240);
    h
}

#[test]
fn a_merge_into_the_first_folded_slot_keeps_the_dots_on_the_target_capsule() {
    for detached in [false, true] {
        let mut h = Host::new(false);
        let work = Rect::new(0., 0., 400., 700.);
        h.input(Input::Viewport(Viewport {
            monitor: work,
            work,
        }));
        let names: Vec<_> = (0..12).map(|i| format!("resident-{i}")).collect();
        if detached {
            h.input(Input::Restore(DetachedGroup {
                members: names.iter().map(|n| id(n)).collect(),
                placement: Placement::clamped(0.5, 0.55),
            }));
        }
        h.input(restore(id("incoming"), Placement::clamped(0.5, 0.85)));
        h.upsert(snapshot("incoming", 0));
        for (i, name) in names.iter().enumerate() {
            let mut a = snapshot(name, 100 - i as u8);
            a.views.compact_leading = Some(View::progress(0.5, None));
            h.upsert(a);
        }
        h.ticks(240);
        let target = h.anchor(&names[0]);
        let target_blob = BlobId::Anchor(target);
        let dots = h.stage.segments(&target_blob).last().unwrap();
        let SegmentKind::Overflow(count) = dots.kind else {
            panic!("合体前应有折叠三点");
        };
        let at = Point::new(dots.rect.x + 1., h.center(target).y + 39.);
        let moving = h.anchor("incoming");
        let flying = BlobId::Anchor(moving);
        h.begin_drag(moving, at);
        h.ticks(180);
        assert!(coupling(&h, &target_blob, &flying).is_some());
        h.input(Input::Up(at));
        assert_eq!(h.anchor("incoming"), target);
        assert_eq!(
            h.stage.segments(&target_blob).last().unwrap().kind,
            SegmentKind::Overflow(count + 1)
        );
        let incoming = Owner::Activity(id("incoming"));
        assert!(
            h.stage
                .segments(&target_blob)
                .all(|s| matches!(s.kind, SegmentKind::Overflow(_)) || s.owner != &incoming)
        );
        let mut flight_frames = 0;
        for _ in 0..180 {
            let mut visible_dots = false;
            h.stage.draw_commands(|cmd| {
                if cmd.path.slot == Slot::Overflow && cmd.opacity > 0. {
                    assert_eq!(*cmd.blob, target_blob, "合体飞行期间三点仍属于目标胶囊");
                    visible_dots = true;
                }
            });
            assert!(visible_dots);
            if h.detached().any(|b| b.id == flying) {
                flight_frames += 1;
            }
            h.tick();
        }
        assert!(flight_frames > 1);
        assert_eq!(h.detached().count(), usize::from(detached));
    }
}

#[test]
fn release_with_velocity_passes_a_parked_blob_without_forming_a_new_bridge() {
    let peer = Point::new(900., 650.);
    let mut h = restored_pair(peer, Point::new(peer.x, 300.));
    let moving = h.anchor("moving");
    let a = BlobId::Anchor(moving);
    let b = BlobId::Anchor(h.anchor("parked"));
    let gap = |h: &Host| contour_gap(h.blob(&a).contour, h.blob(&b).contour);
    h.begin_drag(moving, peer);
    for _ in 0..30 {
        h.tick();
        if gap(&h) < 65. {
            break;
        }
    }
    assert!((12.0..65.0).contains(&gap(&h)));
    assert!(coupling(&h, &a, &b).is_none());
    h.input(Input::Up(h.center(moving)));
    assert_eq!(h.anchor("moving"), moving);
    let mut nearest = f32::INFINITY;
    for _ in 0..180 {
        h.tick();
        nearest = nearest.min(gap(&h));
        assert!(
            coupling(&h, &a, &b).is_none(),
            "independent parking formed a bridge at gap {}",
            gap(&h)
        );
    }
    assert!(
        nearest <= 6.5,
        "release must actually cross the capture threshold ({nearest})"
    );
    assert!(gap(&h) >= 16.);
}

#[test]
fn an_independent_release_preserves_the_retracting_tip_of_its_last_bridge() {
    let peer = Point::new(900., 650.);
    let mut h = restored_pair(peer, Point::new(peer.x, 300.));
    let moving = h.anchor("moving");
    let a = BlobId::Anchor(moving);
    let b = BlobId::Anchor(h.anchor("parked"));
    h.begin_drag(moving, Point::new(peer.x, peer.y - 39.));
    h.ticks(180);
    near(coupling(&h, &a, &b).unwrap(), 24.);
    h.input(Input::Move(Point::new(peer.x, peer.y - 58.)));
    for _ in 0..30 {
        h.tick();
        if contour_gap(h.blob(&a).contour, h.blob(&b).contour) >= 12. {
            break;
        }
    }
    assert!(contour_gap(h.blob(&a).contour, h.blob(&b).contour) >= 12.);
    let tip = coupling(&h, &a, &b).unwrap();
    assert!(tip > 0. && tip < 24.);
    h.input(Input::Up(h.center(moving)));
    assert_eq!(h.anchor("moving"), moving);
    near(coupling(&h, &a, &b).unwrap(), tip);
    h.tick();
    let after = coupling(&h, &a, &b).unwrap();
    assert!(after > 0. && after < tip);
    h.ticks(180);
    assert!(coupling(&h, &a, &b).is_none());
}

#[test]
fn a_parked_blob_accepts_a_new_bridge_while_its_wider_content_reclamps_at_the_edge() {
    let edge = Point::new(viewport().work.right() - 92., 650.);
    let mut h = restored_pair(edge, Point::new(800., 400.));
    let target = h.anchor("parked");
    let moving = h.anchor("moving");
    let a = BlobId::Anchor(moving);
    let b = BlobId::Anchor(target);
    near(h.center(target).x, edge.x);
    h.begin_drag(moving, Point::new(edge.x, edge.y - 50.));
    h.ticks(180);
    assert!(coupling(&h, &a, &b).is_none());
    let mut wide = snapshot("parked", 1);
    wide.views.compact_leading = Some(View::progress(0.5, None));
    wide.views.compact_trailing = Some(View::progress(0.5, None));
    h.upsert(wide);
    let drop = Point::new(edge.x, edge.y - 35.);
    h.input(Input::Move(drop));
    let mut previous_x = edge.x;
    for _ in 0..20 {
        previous_x = h.center(target).x;
        h.tick();
        if contour_gap(h.blob(&a).contour, h.blob(&b).contour) <= 6.5 {
            break;
        }
    }
    assert!(contour_gap(h.blob(&a).contour, h.blob(&b).contour) <= 6.5);
    assert!(h.center(target).x < previous_x);
    assert!(coupling(&h, &a, &b).is_some());
    h.input(Input::Up(drop));
    assert_eq!(h.anchor("moving"), target);
    h.ticks(240);
    assert_eq!(h.detached().count(), 1);
}

#[test]
fn restoring_a_group_keeps_first_occurrences_in_order_in_the_slots_and_next_placement() {
    let mut h = Host::new(true);
    h.input(Input::Restore(group(
        &["c", "a", "c", "b", "a"],
        Point::new(850., 490.),
    )));
    for name in ["b", "a", "c"] {
        h.upsert(snapshot(name, 1));
    }
    h.ticks(240);
    let anchor = h.anchor("a");
    assert_eq!(
        owners(&h, anchor),
        ["c", "a", "b"].map(|name| Owner::Activity(id(name)))
    );
    let drop = Point::new(550., 650.);
    h.input(Input::Down(h.center(anchor), Gesture::Right));
    h.input(Input::Move(drop));
    h.ticks(180);
    h.input(Input::Up(drop));
    assert_eq!(
        h.stage.drain_events().collect::<Vec<_>>(),
        [StageEvent::Placements(vec![group(&["c", "a", "b"], drop)])]
    );
}

#[test]
fn a_click_suppresses_hover_on_the_segment_that_moves_under_the_pointer() {
    let mut h = Host::new(false);
    let mut first = keyed_snapshot("first", 3);
    first.views.compact_leading = Some(View::text("Wide segment", TextStyle::Label).key("element"));
    h.upsert(first);
    h.upsert(snapshot("second", 2));
    h.upsert(snapshot("third", 1));
    h.ticks(180);
    let slot = h.segment("first").rect;
    let click = Point::new(slot.right() - 5., slot.midpoint().y);
    h.input(Input::Move(click));
    h.ticks(160);
    near(h.segment("first").surface_alpha, 41. / 255.);
    h.click(click);
    for _ in 0..180 {
        h.tick();
        near(h.segment("second").surface_alpha, 0.);
    }
    let second = Some(Owner::Activity(id("second")));
    assert_eq!(h.stage.hit_test(click).unwrap().owner, second);
    for distance in [0., 1., 1.99] {
        h.input(Input::Move(Point::new(click.x + distance, click.y)));
        for _ in 0..40 {
            h.tick();
            near(h.segment("second").surface_alpha, 0.);
        }
    }
    let moved = Point::new(click.x + 2., click.y);
    assert_eq!(h.stage.hit_test(moved).unwrap().owner, second);
    h.input(Input::Move(moved));
    h.ticks(180);
    near(h.segment("second").surface_alpha, 41. / 255.);
}
