//! The transparent pod window root: bubble stage, composer and popover.

use super::*;
use gpui::AnyElement;

/// The pod's frame for the current state.
fn frame(window: &Window, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let onboarding = layout::onboarding_companion(window).is_some();
    div()
        .id("companion-pod")
        .key_context(POD_KEY_CONTEXT)
        .relative()
        .size_full()
        .bg(gpui::transparent_black())
        .font_family(resolve_ui_font_family(cx))
        .text_color(theme.ink)
        .p(px(14.))
        .v_flex()
        .justify_end()
        .gap(px(10.))
        .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
            this.open_settings(cx);
        }))
        .on_action(cx.listener(|this, _: &ToggleAutoMic, _, cx| {
            voice::toggle_auto_mic(this, cx);
        }))
        .on_action(cx.listener(|this, _: &StopOrCancel, _, cx| {
            voice::stop_or_cancel(this, cx);
        }))
        .child(pod::render_bubble_stage(window, cx))
        .when(!onboarding, |root| {
            root.children(attachments::chips(window, &theme, cx))
                .child(composer::render_capsule_dock(window, cx))
        })
        .when(window.menu_open, |root| {
            root.child(menu::render_menu(window, &theme, cx))
        })
        .into_any_element()
}

impl Render for Window {
    fn render(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(renderer) = &self.renderer {
            use ene_client_core::behavior::Activity;
            let status = layout::pod_status(self);
            let activity = if !status.connected {
                Activity::Offline
            } else if status.approvals {
                Activity::Approval
            } else if status.listening {
                Activity::Listening
            } else if status.streaming || status.sending {
                Activity::Thinking
            } else {
                Activity::Idle
            };
            renderer.activity(&self.companion, activity);
        }
        let desired = layout::desired_size(self);
        layout::apply_size(self, desired, window, cx);
        #[cfg(windows)]
        if let Some(pod) = ene_platform_os::window::PodWindow::for_window(window) {
            pod.keep_topmost();
        }
        frame(self, cx)
    }
}
