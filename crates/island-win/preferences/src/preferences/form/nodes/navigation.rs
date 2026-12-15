use super::*;
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use std::rc::Rc;

struct Choice {
    label: SharedString,
    binding: Option<Binding>,
    destructive: bool,
}

impl Choice {
    fn activate(
        &self,
        p: &mut Panel,
        page: &Weak<PrefsPage>,
        plugin: &str,
        w: &mut Window,
        cx: &mut Context<Panel>,
    ) {
        let Some(b) = &self.binding else { return };
        // 即便动作仍然同名，旧菜单和原生对话框的结果也不能投给新快照。
        if !page.ptr_eq(&p.fields.page)
            || !p.fields.current(&p.snapshot, b)
            || w.has_active_dialog(cx)
        {
            return;
        }
        if let Source::Action(session, action) = &b.source {
            if p.submitted.contains(&key((session, action))) {
                return;
            }
            if p.draft()
                .is_some_and(|(_, draft)| draft.on_close == *action)
            {
                p.cancel_draft(w, cx);
                return;
            }
        }
        if !p.prepare(b, w, cx) {
            return;
        }
        let command = b.command(None);
        if self.destructive {
            // 选择菜单项或对话框按钮都不能替代宿主的破坏性操作确认。
            let prompt = (
                format!("确认“{}”？", self.label),
                format!("将由“{plugin}”执行此操作，更改可能无法撤销。"),
                "继续",
            );
            p.confirm_field(b, prompt, command, w, cx);
        } else {
            p.send(command, cx);
        }
    }
}

impl Form<'_, '_> {
    pub(super) fn link(&self, id: u64, label: &str, url: &str) -> Div {
        let c = self.panel.colors;
        let locked = self.locked();
        // gpui-base 的 Link 支持键盘和禁用态；只将快照中的规范 HTTPS 地址交给系统。
        let link = focus_target(gpui_base::Link::new(id))
            .href(url.to_owned())
            .accessibility_label(label.to_owned())
            .disabled(locked)
            .text_color(if locked { c.disabled } else { c.accent })
            .rounded(radius::CONTROL)
            .border(stroke::STRONG)
            .border_color(transparent_black())
            .focus_visible(move |s| s.border_color(c.accent))
            .when(!locked, |el| el.cursor_pointer().hover(|s| s.underline()))
            .child(label.to_owned())
            .open_with(|href, _, _, cx| {
                if let Ok(url) = http_client::Url::parse(href)
                    && url.scheme() == "https"
                    && url.as_str() == href
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port() != Some(0)
                {
                    cx.open_url(href);
                }
            });
        row().child(link)
    }

    pub(super) fn popup(
        &mut self,
        session: &Session,
        id: u64,
        label: &str,
        actions: &[PrefsAction],
        dialog: Option<(&str, &str)>,
    ) -> Div {
        let page = self.panel.fields.page.clone();
        // 下拉菜单会缓存创建时的选项，换页必须连同旧弹层一起撤下。
        let id = key((id, page.as_ptr()));
        let trigger = button(id, label.to_owned())
            .max_w_full()
            .dropdown_caret(dialog.is_none());
        if self.locked() {
            return row().child(trigger.disabled(true));
        }
        let choices: Rc<[Choice]> = actions
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                let enabled = !a.disabled
                    && !a.loading
                    && !self
                        .panel
                        .submitted
                        .contains(&key((session.id, &a.on_click)));
                // 原生按钮不支持逐项禁用，过滤后按同一列表解释返回下标。
                (enabled || dialog.is_none()).then(|| Choice {
                    label: a.label.clone().into(),
                    binding: enabled.then(|| self.bind(session, key((id, i)), &a.on_click)),
                    destructive: a.style == ActionStyle::Destructive,
                })
            })
            .collect();
        if choices.is_empty() {
            return row().child(trigger.disabled(true));
        }
        let plugin = self.plugin.name.clone();
        let Some((title, message)) = dialog else {
            let choose = self.cx.listener(move |p, item: &Choice, w, cx| {
                item.activate(p, &page, &plugin, w, cx);
            });
            return menu(trigger, choices, choose);
        };
        let state = self
            .window
            .use_keyed_state(("dialog", id), self.cx, |_, cx| (cx.focus_handle(), false));
        let title = title.to_owned();
        let message = message.to_owned();
        let trigger = trigger.track_focus(&state.read(self.cx).0);
        row().child(trigger.on_click(self.cx.listener(move |p, _, w, cx| {
            if state.read(cx).1
                || w.has_active_dialog(cx)
                || !choices[0]
                    .binding
                    .as_ref()
                    .is_some_and(|b| p.fields.current(&p.snapshot, b))
            {
                return;
            }
            // 首项也是默认项；Esc、关闭窗口和显式取消都不对应插件动作。
            let mut answers = vec![PromptButton::cancel("取消")];
            answers.extend(choices.iter().map(|a| PromptButton::new(a.label.clone())));
            state.update(cx, |(_, active), _| *active = true);
            let result = w.prompt(PromptLevel::Info, &title, Some(&message), &answers, cx);
            let (state, choices) = (state.clone(), choices.clone());
            let (page, plugin) = (page.clone(), plugin.clone());
            cx.spawn_in(w, async move |weak, cx| {
                let answer = result.await;
                let _ = weak.update_in(cx, |p, w, cx| {
                    state.update(cx, |(_, active), _| *active = false);
                    if !state.read(cx).0.is_rendered(w) {
                        return;
                    }
                    match answer {
                        Ok(0) => {}
                        Ok(i) => {
                            if let Some(item) = choices.get(i - 1) {
                                item.activate(p, &page, &plugin, w, cx);
                            }
                        }
                        Err(_) => {
                            p.error = Some("无法打开操作对话框".into());
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        })))
    }
}

fn menu(
    trigger: Button,
    choices: Rc<[Choice]>,
    choose: impl Fn(&Choice, &mut Window, &mut App) + 'static,
) -> Div {
    let choose = Rc::new(choose);
    // GPUI 菜单负责方向键跳过禁用项、Esc 收起和焦点归还。
    row().child(trigger.dropdown_menu(move |menu, _, _| {
        let mut menu = menu.scrollable(true);
        for (i, choice) in choices.iter().enumerate() {
            let item = PopupMenuItem::new(choice.label.clone())
                .when(choice.destructive, PopupMenuItem::danger)
                .disabled(choice.binding.is_none());
            let (choose, choices) = (choose.clone(), choices.clone());
            menu = menu.item(item.on_click(move |_, w, cx| choose(&choices[i], w, cx)));
        }
        menu
    }))
}

#[cfg(test)]
mod tests {
    use super::{ActionId, Binding, Choice, Rc, Source, button, menu};
    use gpui::{FocusHandle, TestAppContext, Window, div, prelude::*};
    use std::cell::Cell;

    struct Menu {
        focus: FocusHandle,
        picked: Rc<Cell<bool>>,
    }

    impl Render for Menu {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let trigger = button("trigger", "操作").track_focus(&self.focus);
            let choices = Rc::from([
                Choice {
                    label: "禁用".into(),
                    binding: None,
                    destructive: false,
                },
                Choice {
                    label: "执行".into(),
                    binding: Some(Binding {
                        id: 1,
                        source: Source::Action(1, ActionId::Inline(2)),
                    }),
                    destructive: false,
                },
            ]);
            let picked = self.picked.clone();
            div()
                .on_key_down(|e, _, _| assert_ne!(e.keystroke.key, "escape", "Esc 穿透到页面"))
                .child(menu(trigger, choices, move |choice, _, _| {
                    assert!(choice.binding.is_some());
                    picked.set(true);
                }))
        }
    }

    #[gpui::test]
    fn menu_escape_restores_focus_and_keyboard_skips_disabled_items(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_reduce_motion(true);
        });
        let picked = Rc::new(Cell::new(false));
        let (view, cx) = cx.add_window_view(|_, cx| Menu {
            focus: cx.focus_handle(),
            picked: picked.clone(),
        });
        cx.update(|w, cx| {
            w.draw(cx).clear(cx);
            let focus = view.read(cx).focus.clone();
            focus.focus(w, cx);
        });
        cx.simulate_keystrokes("enter down escape");
        assert!(!picked.get());
        assert!(cx.update(|w, cx| view.read(cx).focus.is_focused(w)));
        cx.simulate_keystrokes("space down enter");
        assert!(picked.get());
    }
}
