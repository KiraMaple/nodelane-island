use super::*;

fn fraction(response: f32) -> f32 {
    let t = std::f32::consts::TAU * FRAME.as_secs_f32() / response;
    1. - (1. + t) * (-t).exp()
}

#[test]
fn reduced_morph_and_hidden_sample_the_critical_shape_spring_without_scale() {
    let mut h = Host::new(true);
    let dock = BlobId::Anchor(Anchor::Dock);
    let idle = h.blob(&dock).contour.rect();
    h.upsert(snapshot("first", 1));
    h.tick();
    let first = h.blob(&dock).contour.rect();
    h.ticks(180);
    let compact = h.blob(&dock).contour.rect();
    near(
        first.width,
        idle.width + (compact.width - idle.width) * fraction(0.12),
    );
    near(
        first.height,
        idle.height + (compact.height - idle.height) * fraction(0.12),
    );
    h.input(Input::Hidden(true));
    h.tick();
    let hiding = h.blob(&dock);
    near(hiding.opacity, 1. - fraction(0.12));
    near(hiding.contour.rect().y, compact.y - 24. * fraction(0.12));
    assert_eq!(hiding.contour.blob.width, compact.width);
    assert_eq!(hiding.contour.blob.height, compact.height);
    h.ticks(180);
    assert!(h.stage.frame().blobs.is_empty());
    assert_eq!(h.ticks(5), 0);
    assert_eq!(h.stage.next_deadline(), None);
}

#[test]
fn a_banner_on_hidden_idle_has_no_anchor_even_during_its_first_frames() {
    for reduced in [false, true] {
        let mut h = Host::new(reduced);
        h.input(Input::IdleVisible(false));
        h.ticks(180);
        assert!(h.stage.frame().blobs.is_empty());
        h.input(alert("banner", "alert"));
        for _ in 0..120 {
            h.tick();
            assert!(
                h.stage
                    .frame()
                    .blobs
                    .iter()
                    .all(|b| b.id != BlobId::Anchor(Anchor::Dock))
            );
        }
        let expanded = h.blob(&BlobId::Expanded(Anchor::Dock));
        near(expanded.contour.rect().y, viewport().work.y + 8.);
        assert_eq!(expanded.opacity, 1.);
    }
}

#[test]
fn reduced_idle_and_single_segment_keep_their_contour_through_hover_and_press() {
    use island_core::view::Color;
    let alpha = |color: Color| f32::from(color.a) / 255.;
    for (occupied, attached, hover_first) in [
        (false, false, false),
        (false, false, true),
        (true, false, false),
        (true, false, true),
        (true, true, true),
        (false, true, false),
    ] {
        let mut h = Host::new(true);
        if occupied {
            h.upsert(snapshot("resident", 1));
        }
        if attached {
            h.input(alert("banner", "alert"));
        }
        h.ticks(180);
        let dock = BlobId::Anchor(Anchor::Dock);
        let rest = h.blob(&dock).contour;
        let surface = |h: &Host| {
            let mut sample = None;
            h.stage.segment_surfaces(&dock, |rect, alpha| {
                assert!(sample.replace((rect, alpha)).is_none());
            });
            sample
        };
        let start = if hover_first {
            h.input(Input::Move(rest.center));
            h.ticks(180);
            let hover = h.blob(&dock);
            assert_eq!(hover.contour, rest);
            near(hover.stroke_alpha.0, 0.24);
            near(hover.stroke_alpha.1, 0.12);
            let (rect, a) = surface(&h).expect("hover brightens the inset capsule");
            assert_eq!(rect, rest.rect().outset(-4.));
            near(a, alpha(Color::SURFACE_HOVER));
            a
        } else {
            assert!(surface(&h).is_none());
            0.
        };
        h.input(left_down(rest.center));
        h.now += Duration::from_millis(2);
        h.stage.advance(0.002, h.now);
        assert_eq!(h.blob(&dock).contour, rest);
        let (rect, actual) = surface(&h).expect("press begins on the first frame");
        assert_eq!(rect, rest.rect().outset(-4.));
        let omega_t = std::f32::consts::TAU * 0.002 / 0.08;
        let step = 1. - (1. + omega_t) * (-omega_t).exp();
        let expected = start + (alpha(Color::SURFACE_PRESSED) - start) * step;
        assert!(
            (actual - expected).abs() < 0.00001,
            "{actual} vs {expected}"
        );
    }
}

#[test]
fn reduced_restore_drag_and_release_sample_their_own_position_springs() {
    let mut h = Host::new(true);
    let start = viewport().dock();
    let dest = Point::new(start.x, start.y + 150.);
    h.input(restore(id("parked"), viewport().placement(dest)));
    h.upsert(snapshot("parked", 1));
    let anchor = h.anchor("parked");
    h.tick();
    near(
        h.center(anchor).y,
        start.y + (dest.y - start.y) * fraction(0.12),
    );
    h.ticks(180);
    near(h.center(anchor).y, dest.y);

    let to = Point::new(dest.x + 12., dest.y);
    h.begin_drag(anchor, to);
    h.tick();
    let released = h.center(anchor);
    near(released.x, dest.x + 12. * fraction(0.10));
    assert_eq!(h.blob(&BlobId::Anchor(anchor)).contour.blob.height, 34.);
    h.input(Input::Up(to));
    h.tick();
    // The landing is the live center. The drag velocity survives release.
    let dt = FRAME.as_secs_f32();
    let omega = std::f32::consts::TAU / 0.10;
    let velocity = 12. * omega.powi(2) * dt * (-omega * dt).exp();
    near(
        h.center(anchor).x,
        released.x + velocity * dt * (-std::f32::consts::TAU / 0.12 * dt).exp(),
    );
    h.ticks(180);
    near(h.center(anchor).x, released.x);
    assert_eq!(h.ticks(5), 0);
}

#[test]
fn reduced_drop_keeps_snap_and_break_thresholds_without_a_drawn_or_hittable_bridge() {
    for (gaps, merges) in [
        (&[6.75][..], false),
        (&[6.5, 11.75][..], true),
        (&[6.5, 12.][..], false),
    ] {
        let mut h = Host::new(true);
        h.upsert(snapshot("resident", 2));
        h.input(restore(id("parked"), Placement::clamped(0.5, 0.4)));
        h.upsert(snapshot("parked", 1));
        h.ticks(180);
        let dock = h.blob(&BlobId::Anchor(Anchor::Dock)).contour;
        let parked = h.anchor("parked");
        let mut to = h.center(parked);
        to.y -= 5.;
        h.begin_drag(parked, to);
        for &gap in gaps {
            to = Point::new(dock.center.x, dock.rect().bottom() + 17. + gap);
            h.input(Input::Move(to));
            h.ticks(180);
            let moving = h.blob(&BlobId::Anchor(parked)).contour;
            near(contour_gap(dock, moving), gap);
            assert!(
                h.stage
                    .frame()
                    .clusters
                    .iter()
                    .all(|c| c.couplings().is_empty())
            );
            assert!(
                h.stage
                    .frame()
                    .hit(Point::new(to.x, dock.rect().bottom() + gap / 2.))
                    .is_none()
            );
        }
        h.input(Input::Up(to));
        h.ticks(180);
        assert_eq!(h.anchor("parked") == Anchor::Dock, merges, "{gaps:?}");
        assert_eq!(h.ticks(4), 0);
    }
}
