use super::*;
use gpui_component::Disableable;
use island_core::{Hotkey, hotkey::HotkeyError};

fn binding(stroke: &Keystroke) -> Result<Hotkey, HotkeyError> {
    // 使用物理键而非输入法产生的字符；允许的组合和系统保留键由宿主统一校验。
    stroke
        .unparse(OperatingSystem::Windows)
        .replace('-', "+")
        .parse()
}

struct Capture {
    focus: FocusHandle,
    hint: Option<&'static str>,
}

pub fn shortcut(
    value: Hotkey,
    locked: bool,
    change: impl Fn(Hotkey, &mut Window, &mut App) + 'static,
) -> Div {
    focus_target(row())
        .justify_end()
        .w(control::SHORTCUT)
        .h(control::HEIGHT)
        .child(container_query(move |_, w, cx| {
            let state = w.use_keyed_state(
                ("hotkey", locked as usize),
                cx,
                |w, cx: &mut Context<Capture>| {
                    let focus = cx.focus_handle();
                    cx.on_blur(&focus, w, |s, w, _| {
                        s.hint = None;
                        w.refresh();
                    })
                    .detach();
                    Capture { focus, hint: None }
                },
            );
            let focus = state.read(cx).focus.clone();
            let Some(hint) = state.read(cx).hint else {
                return row().w_full().justify_end().child(
                    button("capture", value.to_string())
                        .disabled(locked)
                        .accessibility_label(format!("更改快捷键，当前为 {value}"))
                        .track_focus(&focus)
                        .on_click(move |_, w, cx| {
                            focus.focus(w, cx);
                            state.update(cx, |s, _| s.hint = Some("请按组合键，Esc 取消"));
                            w.refresh();
                        }),
                );
            };
            row().w_full().justify_end().child(
                div()
                    .id("recording")
                    .track_focus(&focus)
                    .tab_stop(true)
                    .role(Role::Button)
                    .aria_label(hint)
                    .border(stroke::STRONG)
                    .border_color(gpui_component::ActiveTheme::theme(cx).ring)
                    .rounded(radius::CONTROL)
                    .px(space::MD)
                    .py(space::XS)
                    .child(hint)
                    .on_key_down(move |event, w, cx| {
                        let stroke = &event.keystroke;
                        if stroke.key == "tab" || stroke.is_ime_in_progress() {
                            return;
                        }
                        cx.stop_propagation();
                        w.prevent_default();
                        let hint = if stroke.key == "escape" {
                            None
                        } else {
                            match binding(stroke) {
                                Ok(key) => {
                                    change(key, w, cx);
                                    None
                                }
                                Err(HotkeyError::Reserved) => Some("系统保留组合，请换一个"),
                                Err(HotkeyError::MissingModifier) => {
                                    Some("请同时按 Win、Ctrl 或 Alt")
                                }
                                Err(_) => Some("请用字母、数字、方向键、F 键或空格"),
                            }
                        };
                        state.update(cx, |s, _| s.hint = hint);
                        w.refresh();
                    }),
            )
        }))
}

#[cfg(test)]
mod tests {
    use super::{Hotkey, HotkeyError, Keystroke, binding};

    #[test]
    fn windows_binding_uses_the_same_rules_as_config() {
        let read = |s| binding(&Keystroke::parse(s).unwrap());
        assert_eq!(read("win-alt-i"), Ok(Hotkey::default()));
        assert_eq!(read("ctrl-f12"), Err(HotkeyError::Reserved));
        assert_eq!(read("shift-space"), Err(HotkeyError::MissingModifier));
    }
}
