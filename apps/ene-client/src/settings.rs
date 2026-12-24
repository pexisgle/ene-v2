//! The settings window: its pages, and how a page changes something.
//!
//! A page reads what it shows from the [`Desk`] each time it is drawn and asks
//! whoever keeps it to change it, so the window holds nothing but which page is
//! open. What takes more than a switch or a choice is filled in on a
//! [`sheet`].

mod approvals;
mod companions;
mod connections;
mod controls;
mod declared;
mod device;
mod fields;
mod host;
mod models;
mod plugins;
mod sheet;
mod voice;

use crate::{
    desktop::Desk,
    host::{Answer, Host},
    network::Clients,
    preferences::Preferences,
    state::follow,
    ui::icons::Icon,
};
use anyhow::Result;
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Window, WindowBounds,
    WindowOptions,
    base::StyledExt as _,
    component::{
        TitleBar, WindowExt as _,
        group_box::GroupBoxVariant,
        notification::Notification,
        setting::{
            SelectIndex, SettingGroup, SettingItem, SettingPage, SettingSection, SettingsState,
        },
    },
    div, point, px, size,
};

/// The pages of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Companions,
    Providers,
    Models,
    McpServers,
    Agents,
    HostPlugins,
    Approvals,
    Device,
    Voice,
    DevicePlugins,
    Host,
}

impl Page {
    /// The pages about what the host keeps, for every device that uses it.
    const OF_HOST: [Self; 7] = [
        Self::Companions,
        Self::Providers,
        Self::Models,
        Self::McpServers,
        Self::Agents,
        Self::HostPlugins,
        Self::Approvals,
    ];
    /// The pages about this device alone.
    const OF_DEVICE: [Self; 4] = [Self::Device, Self::Voice, Self::DevicePlugins, Self::Host];

    /// Where the sidebar lists the page.
    fn index(self) -> Option<usize> {
        let mut listed = Self::OF_HOST.iter().chain(&Self::OF_DEVICE);
        listed.position(|page| *page == self)
    }

    /// Turns the window with these `pages` to this one.
    fn show(self, pages: &Entity<SettingsState>, cx: &mut App) {
        let index = SelectIndex {
            page_ix: self.index().unwrap_or_default(),
            group_ix: None,
        };
        pages.update(cx, |pages, cx| pages.set_selected_index(index, cx));
    }

    fn draw(self, cx: &App) -> SettingPage {
        let (title, icon, description) = match self {
            Self::Companions => (
                "コンパニオン",
                Icon::BookUser,
                "一緒に過ごすコンパニオンの性格・姿・声を決めます。",
            ),
            Self::Providers => (
                "モデルの提供元",
                Icon::Plug,
                "対話や読み上げのモデルを借りる先を登録します。",
            ),
            Self::Models => (
                "モデル割り当て",
                Icon::SlidersVertical,
                "どの用途をどのモデルに任せるかを決めます。",
            ),
            Self::McpServers => (
                "MCP サーバー",
                Icon::Plug,
                "コンパニオンに外部のツールを使わせます。",
            ),
            Self::Agents => (
                "外部エージェント",
                Icon::Sparkles,
                "作業を任せられるエージェントを登録します。",
            ),
            Self::HostPlugins => (
                "ホストのプラグイン",
                Icon::Download,
                "ホストで動き、どの端末からも使えるプラグインです。",
            ),
            Self::Approvals => (
                "操作の確認",
                Icon::Shield,
                "コンパニオンが何をする前に確認するかを決めます。",
            ),
            Self::Device => (
                "この端末",
                Icon::Settings,
                "見守り、読み上げ、コンパニオンに使わせる機能を決めます。",
            ),
            Self::Voice => (
                "音声",
                Icon::Mic,
                "マイクの使い方と、発話の聞き取り方を決めます。",
            ),
            Self::DevicePlugins => (
                "端末のプラグイン",
                Icon::Download,
                "この端末だけで動くプラグインです。",
            ),
            Self::Host => (
                "ホスト",
                Icon::Lock,
                "コンパニオンと会話を預かるホストを選びます。",
            ),
        };
        let page = SettingPage::new(title)
            .icon(icon)
            .description(description)
            .resettable(false);
        if Self::OF_HOST.contains(&self) && !host(cx).connected() {
            return page.group(note("ホストにつながると表示されます。"));
        }
        page.groups(match self {
            Self::Companions => companions::groups(cx),
            Self::Providers => connections::providers(cx),
            Self::Models => models::groups(cx),
            Self::McpServers => connections::mcp_servers(cx),
            Self::Agents => connections::agents(cx),
            Self::HostPlugins => plugins::of_host(cx),
            Self::Approvals => approvals::groups(cx),
            Self::Device => device::groups(cx),
            Self::Voice => voice::groups(cx),
            Self::DevicePlugins => plugins::of_device(cx),
            Self::Host => host::groups(cx),
        })
    }
}

/// A group that only says something.
fn note(text: &'static str) -> SettingGroup {
    SettingGroup::new().item(SettingItem::render(move |_, _, _| {
        div().text_sm().child(text)
    }))
}

/// The settings window, from when it is asked for until it closes.
pub(crate) enum Open {
    /// It is on its way and shows this page then.
    Opening(Page),
    There {
        window: AnyWindowHandle,
        pages: Entity<SettingsState>,
    },
}

impl Open {
    pub(crate) fn window(&self) -> Option<AnyWindowHandle> {
        match self {
            Self::Opening(_) => None,
            Self::There { window, .. } => Some(*window),
        }
    }
}

/// Shows `page`, in the window that is open or in a new one.
pub(crate) fn open(page: Page, cx: &mut App) {
    // Whoever asks may be drawing or changing the window that is to show it.
    cx.defer(move |cx| match &mut cx.global_mut::<Desk>().settings {
        Some(Open::There { window, pages }) => {
            let (window, pages) = (*window, pages.clone());
            page.show(&pages, cx);
            let _closed = window.update(cx, |_, window, _| window.activate_window());
        }
        Some(Open::Opening(wanted)) => *wanted = page,
        settings @ None => {
            *settings = Some(Open::Opening(page));
            show(cx);
        }
    });
}

/// Opens the window, which then shows the page that was asked for last.
fn show(cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds(cx))),
        window_min_size: Some(size(px(680.), px(480.))),
        app_id: Some("ene-client".into()),
        ..TitleBar::window_options()
    };
    let opening = gpui::open_window(options, cx, |window, cx| {
        window.set_window_title("設定 — ene");
        let studio = cx.new(|cx| Studio::new(window, cx));
        let pages = studio.read(cx).pages.clone();
        let there = Open::There {
            window: window.window_handle(),
            pages: pages.clone(),
        };
        let asked = cx.global_mut::<Desk>().settings.replace(there);
        if let Some(Open::Opening(page)) = asked {
            page.show(&pages, cx);
        }
        studio
    });
    cx.spawn(async move |cx| {
        if let Err(error) = opening.await {
            tracing::error!(%error, "the settings window could not be opened");
            cx.update(|cx| cx.global_mut::<Desk>().settings = None);
        }
    })
    .detach();
}

/// Opens on the left, so the avatar in the middle of the screen stays in view.
fn bounds(cx: &App) -> Bounds<Pixels> {
    let wanted = size(px(900.), px(740.));
    let Some(display) = cx.primary_display() else {
        return Bounds::centered(None, wanted, cx);
    };
    let screen = display.bounds();
    let margin = px(48.);
    let fitting = size(
        wanted.width.min(screen.size.width - margin * 2.),
        wanted.height.min(screen.size.height - margin * 2.),
    );
    Bounds::new(
        point(screen.left() + margin, screen.top() + margin),
        fitting,
    )
}

struct Studio {
    pages: Entity<SettingsState>,
}

impl Studio {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // What is read from an entity is drawn again when it changes; the rest
        // of the desk says so through its channels.
        let desk = Desk::of(cx);
        follow(desk.preferences.watch(), cx);
        follow(desk.ears.status(), cx);
        follow(desk.remote.watch(), cx);
        follow(desk.plugins.rows.clone(), cx);
        follow(desk.plugins.fetching.clone(), cx);
        Self {
            pages: cx.new(|cx| SettingsState::new(window, cx)),
        }
    }
}

impl Render for Studio {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = |heading, pages: &[Page]| {
            let section = SettingSection::new(heading);
            pages
                .iter()
                .fold(section, |section, page| section.page(page.draw(cx)))
        };
        div()
            .size_full()
            .v_flex()
            .child(TitleBar::new().child("設定 — ene"))
            .child(
                div().flex_1().min_h_0().child(
                    gpui::component::setting::Settings::new("settings")
                        .state(&self.pages)
                        .with_group_variant(GroupBoxVariant::Outline)
                        .section(section("ホスト", &Page::OF_HOST))
                        .section(section("この端末", &Page::OF_DEVICE)),
                ),
            )
    }
}

fn host(cx: &App) -> &Host {
    Desk::of(cx).host.read(cx)
}

/// Has the host do something. What changed comes back as an event, so whatever
/// it answers is dropped.
fn order<F, T, E>(cx: &App, order: impl FnOnce(Clients) -> F) -> Answer<()>
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    E: Into<anyhow::Error>,
{
    host(cx).ask(|clients| {
        let done = order(clients);
        async move { done.await.map(drop).map_err(Into::into) }
    })
}

/// Has the host do something, and says so here when it did not.
fn tell<F, T, E>(cx: &App, order: impl FnOnce(Clients) -> F)
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    E: Into<anyhow::Error>,
{
    heed(self::order(cx, order), cx);
}

/// Says here why something was not done, if it was not.
fn heed(done: Answer<()>, cx: &App) {
    cx.spawn(async move |cx| {
        if let Err(reason) = done.await {
            cx.update(|cx| complain(reason, cx));
        }
    })
    .detach();
}

/// Changes what this device remembers.
fn prefer(cx: &mut App, edit: impl FnOnce(&mut Preferences)) {
    if let Err(error) = Desk::of(cx).preferences.change(edit) {
        tracing::warn!(%error, "the preferences could not be saved");
        complain("設定を保存できませんでした。", cx);
    }
}

/// Says in the settings window why something was not done.
fn complain(reason: impl Into<SharedString>, cx: &mut App) {
    let note = Notification::error(reason);
    over(cx, |window, cx| window.push_notification(note, cx));
}

/// Shows something over the settings window, if it is still open.
fn over(cx: &mut App, show: impl FnOnce(&mut Window, &mut App) + 'static) {
    // The window may be handling the click that led here.
    cx.defer(move |cx| {
        let window = Desk::of(cx).settings.as_ref().and_then(Open::window);
        if let Some(window) = window {
            let _closed = window.update(cx, |_, window, cx| show(window, cx));
        }
    });
}

/// A window for the tests of the editors.
#[cfg(test)]
mod testing {
    use super::{
        sheet::{Editor, Sheet},
        *,
    };
    use gpui::{TestAppContext, VisualTestContext};

    /// Shows `editor` on a sheet in a window of its own.
    pub(super) fn sheet<E: Editor>(
        cx: &mut TestAppContext,
        editor: E,
    ) -> (Entity<Sheet<E>>, &mut VisualTestContext) {
        cx.update(gpui::component::init);
        let opening = cx.update(|cx| {
            gpui::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| Sheet::new(editor, cx))
            })
        });
        let opened = cx.foreground_executor().block_test(opening);
        let (window, sheet) = opened.unwrap();
        (sheet, VisualTestContext::from_window(window, cx).into_mut())
    }
}
