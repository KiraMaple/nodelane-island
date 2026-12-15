use super::*;
use island_core::{activity::ExpandedSize, view::ViewKind};

const STYLE: TextStyle = TextStyle::Subtitle;

fn reader(text: &str, key: &str) -> ActivityViews {
    let body = View::new(ViewKind::ScrollText {
        content: text.into(),
        style: STYLE,
        color: None,
        generation: 1,
    });
    ActivityViews {
        compact_leading: Some(View::text("阅读", TextStyle::Label)),
        expanded: ExpandedViews {
            size: ExpandedSize::Xl,
            center: Some(View::text("海边的早晨", TextStyle::Title)),
            bottom: Some(body.key(key)),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn body(d: &Desktop) -> (Rect, f32, usize, usize) {
    let mut result = None;
    d.stage.draw_commands(|c| {
        if let Paint::ScrollText(run) = c.paint
            && c.interactive
        {
            let rows = d.gpu.layouts.scroll_rows(run).unwrap();
            let h = run.style.metrics().line_height;
            let first = (c.scroll_y / h) as usize;
            let last = ((c.scroll_y + c.layout_size.height) / h).ceil() as usize;
            assert!(rows.len() <= 32);
            for i in first..last.min(run.lines.len()) {
                assert!(rows.iter().any(|&(index, _)| index == i), "missing row {i}");
            }
            result = Some((c.rect, c.scroll_y, run.lines.len(), run.lines[first]));
        }
    });
    result.unwrap()
}

#[test]
fn scroll_text_transient_keeps_static_pixels_during_hover_and_wheel() -> TestResult {
    let mut d = Desktop::new(1.25, false)?;
    let area = Rect::new(0., 0., 952., 512.);
    let mut host = Stage::new(
        Viewport {
            monitor: area,
            work: area,
        },
        false,
        d.gpu.layouts.clone(),
    );
    let mut views = reader(&"沿海岸线前行\n".repeat(24), "article");
    views.expanded.trailing = Some(View::button(View::symbol("Copy")));
    let article = ActivitySnapshot {
        id: ActivityId::new("test", "reading"),
        channel: "default".into(),
        priority: 1,
        active: false,
        accent: None,
        views,
    };
    host.handle(
        Input::Command(HostCommand::Transient(Box::new(article))),
        d.now,
    );
    // 故意传入半像素点，覆盖非整数缩放下取整与亚像素采样之间的跳变。
    let origin = Point::new(600.5 / d.scale, 160.5 / d.scale);
    assert!(host.sync_transient(&mut d.stage, origin, d.now));
    d.settle();
    d.open();
    d.settle();
    let mut button = None;
    let mut title = None;
    d.stage.draw_commands(|c| match c.paint {
        Paint::Button(_) => button = Some(c.rect.midpoint()),
        Paint::Text(_) => title = Some(c.rect),
        _ => {}
    });
    let rect = body(&d).0;
    let before = d.capture(None)?;
    let commits = d.gpu.draw_commits;
    for (input, fixed) in [
        (Input::Move(button.unwrap()), rect),
        (
            Input::Wheel {
                point: rect.midpoint(),
                delta: -120,
            },
            title.unwrap(),
        ),
    ] {
        d.input(input);
        assert!(d.advance(Duration::from_millis(90)));
        assert!(!d.stage.is_settled());
        let moving = d.capture(None)?;
        for y in (fixed.y * d.scale).ceil() as i32..(fixed.bottom() * d.scale).floor() as i32 {
            for x in (fixed.x * d.scale).ceil() as i32..(fixed.right() * d.scale).floor() as i32 {
                assert_eq!(pixel(&moving, x, y), pixel(&before, x, y), "({x}, {y})");
            }
        }
        assert_eq!(d.gpu.draw_commits, commits);
        d.settle();
        d.gpu.draw(&d.stage, None)?;
    }
    assert!(body(&d).1 > 0.);
    assert_idle(&mut d)?;
    Ok(())
}

#[test]
fn scroll_text_narrow_paragraph_restores_its_byte_after_switch_and_rebuild() -> TestResult {
    let mut d = Desktop::new(1.5, false)?;
    let area = Rect::new(0., 0., 320., 512.);
    d.input(Input::Viewport(Viewport {
        monitor: area,
        work: area,
    }));
    let text = "English_中文标识符_cafe\u{301}👩‍💻🌊".repeat(160);
    d.activity("reading", 1, reader(&text, "a"));
    d.settle();
    d.open();
    d.settle();
    let (r, _, count, _) = body(&d);
    assert!(r.width < 250.);
    let point = r.midpoint();
    let down = Input::Wheel {
        point,
        delta: -i32::MAX,
    };
    d.input(down.clone());
    let pending = body(&d).2;
    d.stage.advance(0., d.now);
    assert_eq!(body(&d).2, pending, "帧采样不补排未读段落");
    let text = format!("{text}末段追加");
    d.activity("reading", 1, reader(&text, "a"));
    assert!(d.stage.next_deadline().is_some());
    d.settle();
    let (_, offset, lines, mark) = body(&d);
    assert!(lines > count && mark > text.len() / 2);
    assert_eq!(
        offset,
        lines as f32 * STYLE.metrics().line_height - r.height
    );
    d.activity("reading", 1, reader("另一篇正文", "b"));
    d.settle();
    d.activity("reading", 1, reader(&text, "a"));
    assert!(d.stage.next_deadline().is_some());
    d.activity("reading", 1, reader("另一篇正文", "b"));
    d.settle();
    d.activity("reading", 1, reader(&text, "a"));
    let mut refreshed = reader(&text, "a");
    refreshed.expanded.center = Some(View::text("状态更新", TextStyle::Title));
    d.activity("reading", 1, refreshed);
    d.settle();
    d.gpu.draw(&d.stage, None)?;
    let layouts = d.gpu.layouts.clone();
    drop(d.gpu);
    d.gpu = Renderer::new(d.window.0, d.scale, layouts, true)?;
    d.gpu.draw(&d.stage, None)?;
    assert_eq!(body(&d), (r, offset, lines, mark));
    assert_idle(&mut d)?;

    d.activity("reading", 1, reader(&format!("另一段{text}"), "b"));
    d.settle();
    d.input(down.clone());
    assert!(d.stage.next_deadline().is_some());
    d.input(Input::Wheel { point, delta: 120 });
    d.settle();
    assert_eq!(body(&d).3, 0);
    d.input(down);
    d.input(Input::Hidden(true));
    assert!(d.stage.next_deadline().is_none());
    Ok(())
}

#[test]
fn scroll_text_inserting_lines_above_the_view_keeps_the_wheel_distance() -> TestResult {
    let mut d = Desktop::new(1., true)?;
    let text = format!(
        "{}{}\n1\n2\n3\n4\n5\n6\n7",
        "a\n".repeat(32),
        "混".repeat(100)
    );
    let mut article = reader(&text, "a");
    article.expanded.size = ExpandedSize::M;
    d.activity("reading", 1, article);
    d.settle();
    d.open();
    d.settle();
    let point = body(&d).0.midpoint();
    d.input(Input::Wheel {
        point,
        delta: -i32::MAX,
    });
    d.settle();
    let (rect, _, count, _) = body(&d);
    d.input(Input::Wheel { point, delta: 120 });
    d.settle();
    let (_, y, rows, _) = body(&d);
    assert!(rows > count);
    assert_eq!(
        y + rect.height,
        (rows - 3) as f32 * STYLE.metrics().line_height
    );
    Ok(())
}
