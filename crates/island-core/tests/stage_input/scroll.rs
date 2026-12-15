use super::*;
use island_core::{activity::ExpandedSize, stage::NavigationKey, view::ViewKind};
use std::sync::Arc;

fn article(key: &str, content: &str) -> ActivitySnapshot {
    let mut a = snapshot("reader", 1);
    a.views.expanded.size = ExpandedSize::Xl;
    a.views.expanded.bottom = Some(
        View::new(ViewKind::ScrollText {
            content: content.into(),
            style: TextStyle::Label,
            color: None,
            generation: 1,
        })
        .key(key),
    );
    a
}

fn open(reduced: bool, text: &str) -> Host {
    let mut h = Host::new(reduced);
    h.upsert(article("one", text));
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    h
}

fn body(h: &Host) -> (Rect, f32, Arc<[usize]>) {
    let mut out = None;
    h.stage.draw_commands(|c| {
        if let Paint::ScrollText(run) = c.paint
            && c.interactive
        {
            near(c.layout_size.width + 8., c.rect.width);
            out = Some((c.rect, c.scroll_y, run.lines.clone()));
        }
    });
    out.expect("visible text viewport")
}

#[test]
fn precision_wheel_reaches_both_ends_and_only_scrolls_over_text() {
    let mut h = open(true, &"甲\r\n\n乙\u{2028}".repeat(8));
    let (rect, _, lines) = body(&h);
    assert_eq!(lines.len(), 25);
    assert_eq!(&lines[..4], &[0, 5, 6, 12]);
    let point = rect.midpoint();
    h.input(Input::Wheel {
        point: Point::new(point.x, rect.y - 20.),
        delta: -120,
    });
    near(body(&h).1, 0.);
    let wheel = |delta| Input::Wheel { point, delta };
    for _ in 0..10 {
        h.input(wheel(-12));
    }
    near(body(&h).1, 48.);
    h.input(wheel(-i32::MAX));
    h.tick();
    near(body(&h).1, 25. * 16. - rect.height);
    h.input(wheel(-i32::MAX));
    assert_eq!(h.ticks(12), 0);
    h.input(wheel(i32::MAX));
    near(body(&h).1, 0.);
    assert!(h.stage.drain_events().next().is_none());
    assert_eq!(h.stage.next_deadline(), None);
}

#[test]
fn two_documents_keep_their_own_reading_position_until_close() {
    let text = "很长的正文".repeat(200);
    let mut h = open(true, &text);
    let point = body(&h).0.midpoint();
    h.input(Input::Wheel { point, delta: -600 });
    h.ticks(180);
    let (_, y, lines) = body(&h);
    let original_byte = lines[(y / 16.) as usize];
    let mut refreshed = article("one", &text);
    refreshed.views.expanded.center = Some(View::text("新标题", TextStyle::Title));
    h.upsert(refreshed);
    h.ticks(180);
    assert!(Arc::ptr_eq(&lines, &body(&h).2));
    let previous = Arc::downgrade(&lines);
    drop(lines);
    h.upsert(article("two", ""));
    h.ticks(180);
    h.upsert(article("two", &text));
    h.ticks(180);
    assert!(previous.upgrade().is_none());
    near(body(&h).1, 0.);
    h.input(Input::Wheel { point, delta: -80 });
    h.ticks(180);
    h.upsert(article("one", &text));
    h.ticks(180);
    near(body(&h).1, y);
    h.upsert(article("one", &(text.clone() + "\n追加一段")));
    h.ticks(180);
    near(body(&h).1, y);
    let area = Rect::new(point.x - 180., 0., 360., 800.);
    h.input(Input::Viewport(Viewport {
        monitor: area,
        work: area,
    }));
    h.ticks(180);
    let (_, y, lines) = body(&h);
    let row = (y / 16.) as usize;
    assert!((lines[row]..lines[row + 1]).contains(&original_byte));
    h.upsert(article("two", &text));
    h.ticks(180);
    let weak = Arc::downgrade(&body(&h).2);
    h.input(Input::OutsideDown);
    h.ticks(180);
    assert!(weak.upgrade().is_none());
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    near(body(&h).1, 0.);
}

#[test]
fn switching_documents_replaces_one_visible_viewport_even_mid_scroll() {
    for reduced in [false, true] {
        let text = "第一篇\n".repeat(24);
        let mut h = open(reduced, &text);
        let point = body(&h).0.midpoint();
        h.input(Input::Wheel { point, delta: -120 });
        h.ticks(5);
        for (key, content, offset) in [("two", "第二篇", 0.), ("one", text.as_str(), 48.)] {
            h.upsert(article(key, content));
            let mut count = 0;
            h.stage.draw_commands(|c| {
                if let Paint::ScrollText(run) = c.paint {
                    count += 1;
                    assert_eq!(&*run.content, content);
                    assert!(c.interactive);
                    near(c.opacity, 1.);
                    near(c.scale, 1.);
                    near(c.scroll_y, offset);
                }
            });
            assert_eq!(count, 1);
            h.tick();
        }
        assert_eq!(h.ticks(12), 0);
    }
}

#[test]
fn navigation_scroll_and_drag_are_interruptible_and_reduced_motion_snaps() {
    let mut h = open(false, &"正文\n".repeat(24));
    let point = body(&h).0.midpoint();
    // 滚轮目标恰好等于随后拖到的位置，起拖也必须立刻接管正在运动的正文。
    h.input(Input::Wheel { point, delta: -120 });
    h.input(left_down(point));
    h.input(Input::Move(Point::new(point.x, point.y - 48.)));
    assert!(h.stage.capturing());
    near(body(&h).1, 48.);
    h.input(Input::CaptureLost);
    assert!(!h.stage.capturing());
    near(body(&h).1, 0.);
    h.input(left_down(point));
    h.input(Input::Up(Point::new(point.x, point.y - 36.)));
    near(body(&h).1, 36.);
    h.input(Input::BeginNavigation);
    h.input(Input::Key(NavigationKey::PageDown));
    h.ticks(6);
    assert!(body(&h).1 > 36. && body(&h).1 < 160.);
    h.input(Input::ReducedMotion(true));
    h.ticks(180);
    near(body(&h).1, 160.);
    h.input(Input::Key(NavigationKey::Up));
    h.tick();
    near(body(&h).1, 144.);
    h.input(Input::Key(NavigationKey::PageUp));
    h.tick();
    near(body(&h).1, 20.);
    assert_eq!(h.ticks(180), 0);
}

#[test]
fn transient_scroll_is_local_and_escape_releases_layout_and_capture() {
    let mut h = Host::new(false);
    let mut child = Host::new(true);
    let origin = Point::new(240., 400.);
    let mut a = Box::new(article("one", &"正文\n".repeat(24)));
    a.views.expanded.background = Some(super::progress::scrolling(false, 900).key("one"));
    h.input(Input::Command(HostCommand::Transient(a.clone())));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    child.click(child.center(Anchor::Dock));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    let point = body(&child).0.midpoint();
    child.input(Input::Wheel { point, delta: -60 });
    child.ticks(180);
    near(body(&child).1, 24.);
    assert!(child.stage.has_background(&BlobId::Expanded(Anchor::Dock)));
    assert_eq!(child.ticks(12), 12);
    h.input(Input::ReducedMotion(true));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(12);
    assert_eq!(child.ticks(12), 0);
    h.input(Input::Command(HostCommand::UpdateTransient(a)));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    near(body(&child).1, 24.);
    let weak = Arc::downgrade(&body(&child).2);
    child.input(left_down(point));
    child.input(Input::Move(Point::new(point.x, point.y - 30.)));
    child.input(Input::Key(NavigationKey::Escape));
    assert!(!transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    assert!(!child.stage.pointer_captured());
    assert!(weak.upgrade().is_none());
    assert!(child.stage.frame().blobs.is_empty());
}
