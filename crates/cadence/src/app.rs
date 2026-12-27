//! 主窗口组合与跨域操作顺序。页面、歌词、播放控制和进度分别由独立实体持有。
//! 阅读顺序和跨模块约束见 docs/architecture.md。

mod account;
mod animation;
mod artist;
mod browser;
mod charts;
mod home;
mod lyrics;
mod lyrics_loading;
mod lyrics_view;
mod music_transfer;
mod navigation;
mod navigation_view;
mod playback;
mod playback_sync;
mod player_view;
mod playlists;
mod preferences;
mod progress_view;
mod queue;
mod search;
mod search_provider;
mod settings;
mod xiaoyue;

#[cfg(test)]
mod tests;

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cadence_api::{ProtocolClient, Track};
use gpui::{prelude::*, *};
use gpui_base::motion::{Transition, transition};
use gpui_component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, Theme, WindowExt as _,
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    h_flex,
    notification::{Notification, NotificationList},
    v_flex,
};

use self::{
    account::{Account, AccountEvent},
    browser::{BrowserEvent, BrowserView},
    lyrics_loading::LyricsCache,
    lyrics_view::{
        CollapseLyrics, LyricsContent, LyricsInput, LyricsView, combined_lyric_frame_interval,
    },
    music_transfer::MusicTransfer,
    playback::{Playback, PlaybackEvent, PlaybackState},
    player_view::{PlayerAction, PlayerControlsView},
    preferences::Preferences,
    progress_view::{PlaybackProgressView, SeekTo},
    settings::{SettingsAction, SettingsPage},
};
use crate::cache::{AudioCache, audio_cache_limit_bytes};
use crate::design::AppFonts;
use crate::http::CachedImageCache;
use crate::icons::{MediaIcon, media_icon, media_icon_hsla};
use crate::library::format_duration;
use crate::lyrics_cache::LyricDiskCache;
use crate::player::AudioPlayer;
use crate::settings::{
    AppSettings, CdnCacheStore, LyricTransitionStyle, PersistedWindowSize, WindowDecoration,
};
use crate::singleflight::SingleFlight;

const PAGE_SIZE: u64 = 100;
const ARTIST_PAGE_SIZE: u64 = 5;
const ARTIST_ALBUM_PAGE_SIZE: u64 = 10;
const SEARCH_PAGE_SIZE: usize = 20;
const LIBRARY_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const PLAYER_BAR_HEIGHT: f32 = 84.;
const WINDOW_CORNER_RADIUS: f32 = 12.;
const MINI_WINDOW_WIDTH: f32 = 420.;
const MINI_WINDOW_HEIGHT: f32 = 132.;
const MINI_QUEUE_PANEL_HEIGHT: f32 = 176.;
const MINI_QUEUE_GAP: f32 = 4.;
const MINI_QUEUE_USEFUL_HEIGHT: f32 = 56.;
const MINI_BOTTOM_PADDING: f32 = 8.;
const MINI_VERTICAL_PADDING: f32 = MINI_BOTTOM_PADDING * 2.;
const MINI_LYRIC_LINE_HEIGHT: f32 = 1.618_034;
const MINI_LYRIC_BOTTOM_SAFETY: f32 = 20.;
const MINI_TRANSITION_TIMEOUT: Duration = Duration::from_millis(600);

struct MiniLyricLayout {
    active_line_height: Pixels,
    secondary_line_height: Pixels,
    show_secondary: bool,
    mounted: bool,
}

fn mini_player_height(viewport_height: Pixels, collapsed_height: Pixels) -> Pixels {
    let height = collapsed_height
        .min(px(MINI_WINDOW_HEIGHT))
        .min(viewport_height)
        .max(px(0.));
    (height - px(MINI_VERTICAL_PADDING)).max(px(0.))
}

fn mini_lyric_layout(
    viewport_height: Pixels,
    collapsed_height: Pixels,
    rem_size: Pixels,
    has_secondary: bool,
) -> MiniLyricLayout {
    let active_line_height = (rem_size * 0.875 * MINI_LYRIC_LINE_HEIGHT).round();
    let secondary_line_height = (rem_size * 0.75 * MINI_LYRIC_LINE_HEIGHT).round();
    let available = (mini_player_height(viewport_height, collapsed_height)
        - px(40. + 4.)
        - px(MINI_LYRIC_BOTTOM_SAFETY))
    .max(px(0.));
    let two_line_height = active_line_height + px(2.) + secondary_line_height;
    let (show_secondary, mounted) = if has_secondary && two_line_height <= available {
        (true, true)
    } else if active_line_height <= available {
        (false, true)
    } else {
        (false, false)
    };
    MiniLyricLayout {
        active_line_height,
        secondary_line_height,
        show_secondary,
        mounted,
    }
}

fn window_is_floating(window: &Window) -> bool {
    matches!(window.window_bounds(), WindowBounds::Windowed(_))
        && !window.is_maximized()
        && !window.is_fullscreen()
}

fn size_matches(left: Size<Pixels>, right: Size<Pixels>) -> bool {
    (f32::from(left.width) - f32::from(right.width)).abs() <= 2.
        && (f32::from(left.height) - f32::from(right.height)).abs() <= 2.
}

fn window_size_for_persistence(
    mini_mode: bool,
    restore_target: Option<Size<Pixels>>,
    floating: bool,
    actual: Size<Pixels>,
) -> Option<Size<Pixels>> {
    if mini_mode || !floating || actual.width <= px(0.) || actual.height <= px(0.) {
        return None;
    }
    if restore_target.is_some_and(|target| !size_matches(actual, target)) {
        return None;
    }
    Some(actual)
}

fn handle_root_key_down(
    event: &KeyDownEvent,
    mini_mode: bool,
    signed_in: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let keystroke = &event.keystroke;
    if mini_mode
        && keystroke.key == "tab"
        && !keystroke.modifiers.control
        && !keystroke.modifiers.alt
        && !keystroke.modifiers.platform
        && !keystroke.modifiers.function
        && !window.has_focused_input(cx)
    {
        if keystroke.modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        window.prevent_default();
        cx.stop_propagation();
        return false;
    }
    if keystroke.key != "space"
        || keystroke.modifiers.modified()
        || !signed_in
        || window.has_focused_input(cx)
        || !window.is_window_active()
    {
        return false;
    }
    let toggle = !event.is_held;
    window.prevent_default();
    cx.stop_propagation();
    toggle
}

fn page_horizontal_padding(narrow: bool) -> Pixels {
    if narrow { px(20.) } else { px(24.) }
}

fn home_content_width(compact: bool, narrow: bool) -> Pixels {
    if narrow {
        px(640.)
    } else if compact {
        px(704.)
    } else {
        px(784.)
    }
}

fn progress_fraction(position: Duration, duration: Duration) -> f32 {
    if duration.is_zero() {
        0.
    } else {
        (position.as_secs_f32() / duration.as_secs_f32()).clamp(0., 1.)
    }
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub struct CadenceView {
    account: Entity<Account>,
    account_menu_open: bool,
    login_panel_open: bool,
    browser: Entity<BrowserView>,

    settings_page: Entity<SettingsPage>,
    progress: Entity<PlaybackProgressView>,
    player_controls: Entity<PlayerControlsView>,
    image_cache: Entity<CachedImageCache>,
    notifications: Entity<NotificationList>,

    pub(crate) playback: Entity<Playback>,
    pub(super) music_transfer: Entity<MusicTransfer>,
    protocol_client: Option<ProtocolClient>,
    quality_menu_open: bool,
    // expanded 是用户目标，visible 包含过渡动画，fully_expanded 用于跳过被遮挡的主页面渲染。
    cover_backdrop_expanded: bool,
    cover_backdrop_visible: bool,
    cover_backdrop_fully_expanded: bool,
    lyrics: Entity<LyricsCache>,
    lyrics_view: Entity<LyricsView>,
    preferences: Entity<Preferences>,
    background_image: Option<Arc<Image>>,
    background_generation: u64,
    mini_mode: bool,
    mini_queue_expanded: bool,
    mini_normal_size: Option<Size<Pixels>>,
    mini_collapsed_size: Option<Size<Pixels>>,
    mini_expanded_width: Option<Pixels>,
    mini_restore_target: Option<Size<Pixels>>,
    mini_generation: u64,
    mini_queue_scroll: UniformListScrollHandle,
    mini_queue_snapshot: Option<Rc<Vec<Arc<Track>>>>,
    mini_queue_snapshot_key: Option<(u64, usize)>,
    mini_scroll_to_current: bool,
    root_focus: FocusHandle,
    mini_queue_button_focus: FocusHandle,

    window_handle: AnyWindowHandle,
    _subscriptions: Vec<Subscription>,
    // 窗口关闭不销毁应用实体；所有 subscribe_in 订阅都在重开时重新绑定。
    _window_subscriptions: Vec<Subscription>,
}

impl CadenceView {
    pub(crate) fn new(
        window: &mut Window,
        settings: AppSettings,
        fonts: AppFonts,
        background_image: Option<Arc<Image>>,
        background_error: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut initial_errors = Vec::new();
        if let Some(error) = background_error {
            initial_errors.push(error);
        }
        let audio = match AudioPlayer::new() {
            Ok(player) => {
                player.set_volume(settings.volume);
                Some(Arc::new(player))
            }
            Err(error) => {
                initial_errors.push(format!(
                    "音频设备初始化失败：{error:#}；仍可浏览 QQ 音乐歌单"
                ));
                None
            }
        };
        let audio_cache =
            match AudioCache::new(audio_cache_limit_bytes(settings.audio_cache_limit_gb)) {
                Ok(cache) => Some(cache),
                Err(error) => {
                    initial_errors.push(format!("音频缓存初始化失败：{error:#}"));
                    None
                }
            };
        let lyric_disk_cache = LyricDiskCache::new().ok();
        let cdn_cache = match CdnCacheStore::load() {
            Ok(cache) => cache,
            Err(error) => {
                initial_errors.push(format!("CDN 缓存读取失败：{error:#}"));
                Default::default()
            }
        };
        let protocol_client = match ProtocolClient::new_with_cdn_cache(cdn_cache)
            .map(|client| client.with_anonymous_guid(settings.client_guid.clone()))
        {
            Ok(client) => Some(client),
            Err(error) => {
                initial_errors.push(format!("QQ 音乐客户端初始化失败：{error:#}"));
                None
            }
        };
        let account =
            cx.new(|_| Account::new(protocol_client.clone(), settings.client_guid.clone()));

        let progress =
            cx.new(|cx| PlaybackProgressView::new(audio.clone(), fonts.monospace.clone(), cx));
        let lyrics_view = cx.new(|_| LyricsView::new(audio.clone(), fonts.lyrics.clone()));
        let player_controls = cx.new(|cx| {
            PlayerControlsView::new(
                settings.volume,
                settings.active_color_theme(cx.window_appearance()),
                settings.playback_quality,
                cx,
            )
        });
        let image_cache = CachedImageCache::new(settings.image_cache_capacity, cx);
        let preferences = cx.new(|cx| Preferences::new(settings, fonts, cx));
        let settings_page = cx.new(|cx| SettingsPage::new(preferences.clone(), window, cx));
        let lyrics = cx.new(|_| LyricsCache::new(lyric_disk_cache));
        let music_transfer = cx.new(|_| MusicTransfer::load());
        let playlist_page_requests = SingleFlight::default();
        let playback = cx.new(|cx| {
            Playback::new(
                PlaybackState::new(audio, &preferences.read(cx).settings),
                account.clone(),
                preferences.clone(),
                lyrics.clone(),
                audio_cache.clone(),
                protocol_client.clone(),
                playlist_page_requests.clone(),
            )
        });
        let browser = cx.new(|cx| {
            BrowserView::new(
                window,
                account.clone(),
                preferences.clone(),
                playback.clone(),
                settings_page.clone(),
                music_transfer.clone(),
                cx,
            )
        });
        let subscriptions = vec![
            cx.observe(&browser, |_, _, cx| cx.notify()),
            cx.observe(&playback, |_, _, cx| cx.notify()),
            cx.observe(&lyrics, |_, _, cx| cx.notify()),
            cx.subscribe(&playback, |this, _, event: &PlaybackEvent, cx| {
                this.handle_playback_event(event, cx)
            }),
            cx.observe(&preferences, |_, _, cx| cx.notify()),
            cx.observe(&account, |_, _, cx| cx.notify()),
            cx.subscribe(&account, |this, _, event: &AccountEvent, cx| {
                this.handle_account_event(event, cx)
            }),
            cx.subscribe(&progress, |this, _, event: &SeekTo, cx| {
                this.playback
                    .update(cx, |playback, cx| playback.seek_to(event.0, cx));
            }),
        ];

        let mut view = Self {
            account,
            account_menu_open: false,
            login_panel_open: false,
            browser,
            settings_page,
            progress,
            player_controls,
            image_cache,
            notifications: cx.new(|cx| NotificationList::new(window, cx)),
            playback,
            music_transfer,
            protocol_client,
            quality_menu_open: false,
            cover_backdrop_expanded: false,
            cover_backdrop_visible: false,
            cover_backdrop_fully_expanded: false,
            lyrics,
            lyrics_view,
            preferences,
            background_image,
            background_generation: 0,
            mini_mode: false,
            mini_queue_expanded: false,
            mini_normal_size: None,
            mini_collapsed_size: None,
            mini_expanded_width: None,
            mini_restore_target: None,
            mini_generation: 0,
            mini_queue_scroll: UniformListScrollHandle::new(),
            mini_queue_snapshot: None,
            mini_queue_snapshot_key: None,
            mini_scroll_to_current: false,
            root_focus: cx.focus_handle(),
            mini_queue_button_focus: cx.focus_handle(),
            window_handle: window.window_handle(),
            _subscriptions: subscriptions,
            _window_subscriptions: Vec::new(),
        };
        view.attach_window(window, cx);
        if !initial_errors.is_empty() {
            view.notify_error(initial_errors.join("；"), cx);
        }
        view.playback.update(cx, |playback, _| {
            playback.start_audio_cache_maintenance();
            playback.start_cdn_maintenance();
        });
        view.account
            .update(cx, |account, cx| account.restore_credential(cx));
        // release 仍可读取账号实体；Rust Drop 阶段已没有 GPUI App 可供生成最后的快照。
        cx.on_release(|this, cx| this.shutdown(cx)).detach();
        cx.on_app_quit(|this, cx| {
            // GPUI 只等待退出 future 200ms，macOS 终止后也不保证返回 main。
            // 在回调返回前排空写入；后台任务不访问 GPUI，退出时同步等待不会形成互相等待。
            this.shutdown(cx);
            async {}
        })
        .detach();
        view
    }

    pub(crate) fn attach_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.set_window_title("Cadence");
        if self.window_handle != window.window_handle() {
            self.notifications = cx.new(|cx| NotificationList::new(window, cx));
            self.mini_mode = false;
            self.mini_queue_expanded = false;
            self.mini_normal_size = None;
            self.mini_collapsed_size = None;
            self.mini_expanded_width = None;
            self.mini_restore_target = None;
            self.mini_generation = self.mini_generation.wrapping_add(1);
            self.mini_queue_scroll = UniformListScrollHandle::new();
            self.mini_queue_snapshot = None;
            self.mini_queue_snapshot_key = None;
            self.mini_scroll_to_current = false;
        }
        self.window_handle = window.window_handle();
        self.browser
            .update(cx, |browser, cx| browser.attach_window(window, cx));
        Theme::global_mut(cx).notification.margins.bottom = px(PLAYER_BAR_HEIGHT + 16.);
        self.lyrics_view
            .update(cx, |view, cx| view.attach_window(cx));
        window.set_inactive_frame_interval(self.inactive_window_frame_interval(cx));
        self.settings_page
            .update(cx, |page, cx| page.attach_window(window, cx));
        self._window_subscriptions = vec![
            cx.subscribe_in(
                &self.browser,
                window,
                |this, _, event: &BrowserEvent, window, cx| {
                    match event {
                        BrowserEvent::ToggleAccountMenu => {
                            this.account_menu_open = !this.account_menu_open;
                            this.quality_menu_open = false;
                        }
                        BrowserEvent::CloseAccountMenu => this.account_menu_open = false,
                        BrowserEvent::OpenLogin => this.open_login(cx),
                        BrowserEvent::Logout => this.logout(cx),
                        BrowserEvent::ToggleMiniMode => {
                            this.set_mini_mode(!this.mini_mode, window, cx)
                        }
                        BrowserEvent::Error(message) => this.notify_error(message.clone(), cx),
                    }
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &self.lyrics_view,
                window,
                |this, _, _: &CollapseLyrics, window, cx| {
                    this.set_cover_backdrop_expanded(false, window, cx);
                },
            ),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.preferences.update(cx, |preferences, cx| {
                    preferences.apply_theme(Some(window), cx)
                })
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                if this.mini_mode {
                    if !window_is_floating(window) {
                        this.exit_mini_layout_for_system();
                        this.root_focus.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    let actual = window.viewport_size();
                    if actual.width > px(0.) && actual.height > px(0.) {
                        let normal = this.mini_normal_size;
                        // 忽略进入迷你态前迟到或恢复普通窗口时迟到的普通尺寸通知。
                        if !normal.is_some_and(|normal| size_matches(actual, normal)) {
                            if this.mini_queue_expanded {
                                this.mini_expanded_width = Some(actual.width);
                            } else {
                                this.mini_collapsed_size = Some(actual);
                            }
                        }
                    }
                    return;
                }
                let floating = window_is_floating(window);
                let actual = window.viewport_size();
                if this.mini_restore_target.is_some() {
                    if !floating {
                        this.mini_restore_target = None;
                        this.mini_normal_size = None;
                        this.mini_generation = this.mini_generation.wrapping_add(1);
                        cx.notify();
                        return;
                    }
                    if window_size_for_persistence(
                        false,
                        this.mini_restore_target,
                        floating,
                        actual,
                    )
                    .is_some()
                    {
                        this.mini_restore_target = None;
                        this.mini_generation = this.mini_generation.wrapping_add(1);
                        this.mini_normal_size = None;
                        this.save_normal_window_size(actual, cx);
                        cx.notify();
                    }
                    return;
                }
                if let Some(actual) = window_size_for_persistence(false, None, floating, actual) {
                    this.save_normal_window_size(actual, cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(
                &self.player_controls,
                window,
                |this, _, action: &PlayerAction, window, cx| {
                    this.handle_player_action(action, window, cx)
                },
            ),
            cx.subscribe_in(
                &self.settings_page,
                window,
                |this, _, action: &SettingsAction, window, cx| {
                    this.handle_settings_action(action, window, cx)
                },
            ),
        ];
        self.progress
            .update(cx, |view, cx| view.attach_window(window, cx));
    }

    fn handle_playback_event(&mut self, event: &PlaybackEvent, cx: &mut Context<Self>) {
        match event {
            PlaybackEvent::TrackStarted {
                mid,
                duration,
                position,
                same_track,
                generation,
            } => {
                let Some((pending, deadline)) =
                    self.playback.read(cx).state.load.pending_presentation()
                else {
                    return;
                };
                if pending != *generation {
                    return;
                }
                if !same_track {
                    self.lyrics_view.update(cx, |view, cx| {
                        view.start_track(mid, self.cover_backdrop_expanded, cx)
                    });
                }
                let visible = self
                    .window_handle
                    .update(cx, |_, window, _| window.is_visible())
                    .unwrap_or(false);
                if !visible {
                    self.release_track_presentation(pending, *position, *duration, cx);
                } else {
                    let position = *position;
                    let duration = *duration;
                    cx.spawn(async move |this, cx| {
                        let executor = cx.background_executor();
                        executor
                            .timer(deadline.saturating_duration_since(executor.now()))
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            if this.release_track_presentation(pending, position, duration, cx) {
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
            PlaybackEvent::Stopped => self.progress.update(cx, |view, cx| view.stop(cx)),
            PlaybackEvent::CloseQualityMenu => self.quality_menu_open = false,
            PlaybackEvent::VolumeChanged(volume) => self
                .player_controls
                .update(cx, |view, cx| view.reset_volume(*volume, cx)),
            PlaybackEvent::Error(message) => self.notify_error(message.clone(), cx),
            PlaybackEvent::PositionTick
            | PlaybackEvent::PlayBrowsedTrack
            | PlaybackEvent::PlaylistLoaded(_) => {}
        }
        cx.notify();
    }

    fn release_track_presentation(
        &mut self,
        generation: u64,
        position: Duration,
        duration: Duration,
        cx: &mut Context<Self>,
    ) -> bool {
        let still_pending = self
            .playback
            .read(cx)
            .state
            .load
            .pending_presentation()
            .is_some_and(|(current, _)| current == generation);
        if !still_pending {
            return false;
        }
        self.progress
            .update(cx, |view, cx| view.start_track(position, duration, cx));
        self.playback.update(cx, |playback, _| {
            playback.state.load.present(generation);
        });
        true
    }

    fn notify_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.notify_status(
            Notification::error(message.into()),
            cx.theme().danger,
            cx.theme().danger_foreground,
            cx,
        );
    }

    fn notify_status(
        &self,
        notification: Notification,
        background: Hsla,
        foreground: Hsla,
        cx: &mut Context<Self>,
    ) {
        let notification = notification
            .bg(background)
            .text_color(foreground)
            .text_center()
            .border_0()
            .rounded(px(9.))
            .py_3();
        let window_handle = self.window_handle;
        let notifications = self.notifications.clone();
        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_, window, cx| {
                notifications.update(cx, |list, cx| list.push(notification, window, cx));
            });
        });
    }

    pub(crate) fn window_size(&self, cx: &App) -> Option<PersistedWindowSize> {
        self.preferences.read(cx).settings.window_size
    }

    pub(crate) fn window_decoration(&self, cx: &App) -> WindowDecoration {
        self.preferences.read(cx).settings.window_decoration
    }

    pub(crate) fn save_preferences(&self, cx: &App) {
        self.preferences.read(cx).save();
    }

    fn dismiss_popovers(&mut self, cx: &mut Context<Self>) {
        if self.account_menu_open || self.quality_menu_open {
            self.account_menu_open = false;
            self.quality_menu_open = false;
            cx.notify();
        }
    }

    fn shutdown(&mut self, cx: &mut App) {
        if self.preferences.read(cx).writer.is_some() {
            self.playback
                .update(cx, |playback, cx| playback.persist_current_playback(cx));
        }
        self.playback.update(cx, |playback, _| {
            if let Some(audio) = playback.state.audio.take() {
                audio.stop();
            }
        });
        self.preferences
            .update(cx, |preferences, _| preferences.finish());
        self.playback
            .update(cx, |playback, _| playback.stop_maintenance());
    }

    pub(super) fn inactive_window_frame_interval(&self, cx: &App) -> Option<Duration> {
        let lyrics = if self.cover_backdrop_visible {
            combined_lyric_frame_interval(
                self.preferences
                    .read(cx)
                    .settings
                    .lyric_highlight_frame_rate,
                self.preferences.read(cx).settings.lyric_scroll_frame_rate,
            )
        } else {
            Some(crate::INACTIVE_WINDOW_FRAME_INTERVAL)
        };
        match (
            lyrics,
            self.preferences
                .read(cx)
                .settings
                .progress_frame_rate
                .frame_interval(),
        ) {
            (Some(lyrics), Some(progress)) => Some(lyrics.min(progress)),
            _ => None,
        }
    }

    pub(super) fn set_cover_backdrop_expanded(
        &mut self,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cover_backdrop_expanded = expanded;
        if !expanded {
            self.cover_backdrop_fully_expanded = false;
        }
        if expanded && !self.cover_backdrop_visible {
            self.cover_backdrop_visible = true;
            self.lyrics_view
                .update(cx, |view, _| view.reset_lyric_animation_frames());
        }
        window.set_inactive_frame_interval(self.inactive_window_frame_interval(cx));
        self.playback
            .update(cx, |playback, _| playback.wake_playback_tick());
        cx.notify();
    }

    fn lyrics_expansion_progress(&mut self, window: &mut Window, cx: &mut Context<Self>) -> f32 {
        // 裁剪与 CSD 图标取同一条动画；子视图中的同名 transition 会形成独立状态。
        let animation = self.preferences.read(cx).settings.lyric_transition;
        let progress = transition(
            ("cover-backdrop", "expansion-progress"),
            if self.cover_backdrop_expanded { 1. } else { 0. },
            Transition::new(Duration::from_millis(u64::from(animation.duration_ms)))
                .ease(move |progress| animation.curve.sample(progress)),
            window,
            cx,
        );
        if self.cover_backdrop_expanded && progress >= 1. {
            self.cover_backdrop_fully_expanded = true;
        }
        let visible = self.cover_backdrop_expanded || progress > 0.;
        if self.cover_backdrop_visible != visible {
            self.cover_backdrop_visible = visible;
            window.set_inactive_frame_interval(self.inactive_window_frame_interval(cx));
        }
        progress
    }

    fn sync_lyrics_view(&mut self, cx: &mut Context<Self>) {
        let track = self.playback.read(cx).state.track();
        let mid = track.map(|track| track.mid.clone()).unwrap_or_default();
        let content = if let Some(lyrics) = self.lyrics.read(cx).adopted.get(&mid) {
            LyricsContent::Ready(lyrics.parsed.clone())
        } else if self.lyrics.read(cx).loading.contains(&mid) {
            LyricsContent::Loading
        } else if let Some(error) = self.lyrics.read(cx).errors.get(&mid) {
            LyricsContent::Error(error.clone())
        } else {
            LyricsContent::Unloaded
        };
        let input = LyricsInput {
            mid,
            cover_url: track.and_then(|track| track.cover_url.clone()),
            duration: self.playback.read(cx).state.duration(),
            content,
            font: self.preferences.read(cx).fonts.lyrics.clone(),
            font_scale: self.preferences.read(cx).settings.lyric_font_scale,
            line_spacing: self.preferences.read(cx).settings.lyric_line_spacing,
            background_min_overlay_percent: self
                .preferences
                .read(cx)
                .settings
                .lyric_background_min_overlay_percent,
            background_chroma: self.preferences.read(cx).settings.lyric_background_chroma,
            background_contrast: self.preferences.read(cx).settings.lyric_background_contrast,
            highlight_frame_rate: self
                .preferences
                .read(cx)
                .settings
                .lyric_highlight_frame_rate,
            scroll_frame_rate: self.preferences.read(cx).settings.lyric_scroll_frame_rate,
            advancing: self.playback.read(cx).state.is_advancing(),
            expanded: self.cover_backdrop_expanded,
            visible: self.cover_backdrop_visible,
        };
        self.lyrics_view.update(cx, |view, cx| {
            view.set_input(input, self.playback.read(cx).state.position, cx)
        });
    }

    fn render_lyrics_layer(
        &self,
        expansion_progress: f32,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        if self
            .playback
            .read(cx)
            .state
            .track()
            .and_then(|track| track.cover_url.as_ref())
            .is_none()
        {
            return div().into_any_element();
        }
        let style = self.preferences.read(cx).settings.lyric_transition.style;
        let available_height = (window.viewport_size().height - px(PLAYER_BAR_HEIGHT)).max(px(0.));
        // 只有已展开的裁剪区域遮挡输入，透明的未展开区域仍交给普通页面。
        div()
            .id("cover-backdrop")
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(PLAYER_BAR_HEIGHT))
            .h(available_height)
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(available_height * expansion_progress)
                    .overflow_hidden()
                    .occlude()
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .map(|layer| match style {
                                LyricTransitionStyle::Reveal => layer.bottom_0(),
                                LyricTransitionStyle::Slide => layer.top_0(),
                            })
                            .h(available_height)
                            // 零高度裁剪仍会执行子视图布局；隐藏时缓存，保留资源预热与状态失效。
                            .child(if self.cover_backdrop_visible {
                                self.lyrics_view.clone().into_any_element()
                            } else {
                                self.lyrics_view
                                    .clone()
                                    .cached(StyleRefinement::default().size_full())
                                    .into_any_element()
                            }),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn reload_background_image(&mut self, cx: &mut Context<Self>) {
        let settings = &self.preferences.read(cx).settings;
        let path = settings.background_image.clone();
        let blur = settings.background_blur;
        self.background_generation = self.background_generation.wrapping_add(1);
        let generation = self.background_generation;
        let Some(path) = path else {
            self.background_image = None;
            cx.notify();
            return;
        };
        let task = cx
            .background_executor()
            .spawn(async move { crate::background::load(std::path::Path::new(&path), blur) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.background_generation != generation {
                    return;
                }
                match result {
                    Ok(image) => this.background_image = Some(image),
                    Err(error) => {
                        this.background_image = None;
                        this.notify_error(format!("背景图片加载失败：{error:#}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_background(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let mut base = theme.background;
        base.a = 1.;
        let layer = div()
            .absolute()
            .inset_0()
            .rounded(px(WINDOW_CORNER_RADIUS))
            .bg(base);
        let Some(image) = self.background_image.clone() else {
            return layer.into_any_element();
        };
        let tint = if matches!(theme.mode, gpui_component::ThemeMode::Dark) {
            hsla(0., 0., 0., 0.24)
        } else {
            hsla(0., 0., 1., 0.14)
        };
        layer
            .child(
                img(image)
                    .absolute()
                    .inset_0()
                    .size_full()
                    .rounded(px(WINDOW_CORNER_RADIUS))
                    .object_fit(ObjectFit::Cover),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(WINDOW_CORNER_RADIUS))
                    .bg(tint),
            )
            .into_any_element()
    }

    fn render_window_controls(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let glyph = hsla(0., 0., 0., 0.55);
        let dot = |id: &'static str,
                   color: Hsla,
                   icon: MediaIcon,
                   action: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>| {
            div()
                .id(id)
                .size(px(24.))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |event, window, cx| action(event, window, cx))
                .child(
                    div()
                        .size(px(16.))
                        .rounded_full()
                        .bg(color)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .opacity(0.)
                                .group_hover("window-controls", |style| style.opacity(1.))
                                .child(media_icon_hsla(icon, glyph, px(10.))),
                        ),
                )
        };
        let maximize = cx.listener(|this, _: &ClickEvent, window, cx| {
            if this.mini_mode {
                this.set_mini_mode(false, window, cx);
            } else {
                window.zoom_window();
            }
        });
        h_flex()
            .id("window-controls")
            .group("window-controls")
            .absolute()
            .top(px(20.))
            .left(px(8.))
            .gap(px(2.))
            .child(dot(
                "window-close",
                rgb(0xff5f57).into(),
                MediaIcon::WindowClose,
                Box::new(|_, window, _| window.remove_window()),
            ))
            .child(dot(
                "window-minimize",
                rgb(0xfebc2e).into(),
                MediaIcon::WindowMinimize,
                Box::new(|_, window, _| window.minimize_window()),
            ))
            .child(dot(
                "window-maximize",
                rgb(0x28c840).into(),
                if window.is_maximized() {
                    MediaIcon::WindowRestore
                } else {
                    MediaIcon::WindowMaximize
                },
                Box::new(maximize),
            ))
            .into_any_element()
    }

    fn save_normal_window_size(&self, size: Size<Pixels>, cx: &mut Context<Self>) {
        let width = f32::from(size.width).round() as u32;
        let height = f32::from(size.height).round() as u32;
        if width > 0 && height > 0 {
            let value = Some(PersistedWindowSize { width, height });
            self.preferences.update(cx, |preferences, _| {
                preferences.settings.window_size = value;
            });
        }
    }

    fn restore_normal_size(&mut self, cx: &mut Context<Self>) -> Size<Pixels> {
        let target = self
            .mini_normal_size
            .filter(|size| size.width > px(0.) && size.height > px(0.))
            .unwrap_or_else(|| crate::initial_window_size(self.window_size(cx), cx));
        self.mini_normal_size = Some(target);
        target
    }

    fn exit_mini_layout_for_system(&mut self) {
        self.mini_mode = false;
        self.mini_queue_expanded = false;
        self.mini_normal_size = None;
        self.mini_collapsed_size = None;
        self.mini_expanded_width = None;
        self.mini_restore_target = None;
        self.mini_generation = self.mini_generation.wrapping_add(1);
        self.mini_queue_snapshot = None;
        self.mini_queue_snapshot_key = None;
        self.mini_scroll_to_current = false;
    }

    fn schedule_mini_restore_timeout(&mut self, cx: &mut Context<Self>, generation: u64) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(MINI_TRANSITION_TIMEOUT)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.mini_generation == generation && this.mini_restore_target.take().is_some() {
                    this.mini_normal_size = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn schedule_mini_expand_timeout(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        generation: u64,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(MINI_TRANSITION_TIMEOUT)
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.mini_generation != generation
                    || !this.mini_mode
                    || !this.mini_queue_expanded
                {
                    return;
                }
                if this.mini_queue_available_height(window) < px(MINI_QUEUE_USEFUL_HEIGHT) {
                    this.collapse_mini_queue(window, cx, true);
                }
            });
        })
        .detach();
    }

    fn start_normal_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.restore_normal_size(cx);
        self.mini_mode = false;
        self.mini_queue_expanded = false;
        self.mini_collapsed_size = None;
        self.mini_expanded_width = None;
        self.mini_queue_snapshot = None;
        self.mini_queue_snapshot_key = None;
        self.mini_scroll_to_current = false;
        self.mini_generation = self.mini_generation.wrapping_add(1);
        self.mini_restore_target = Some(target);
        let generation = self.mini_generation;
        self.root_focus.focus(window, cx);
        window.resize(target);
        self.schedule_mini_restore_timeout(cx, generation);
        cx.notify();
    }

    fn restore_normal_from_account(&mut self, cx: &mut Context<Self>) {
        let target = self.restore_normal_size(cx);
        self.mini_mode = false;
        self.mini_queue_expanded = false;
        self.mini_collapsed_size = None;
        self.mini_expanded_width = None;
        self.mini_queue_snapshot = None;
        self.mini_queue_snapshot_key = None;
        self.mini_scroll_to_current = false;
        self.mini_generation = self.mini_generation.wrapping_add(1);
        let generation = self.mini_generation;
        self.mini_restore_target = Some(target);
        let resized = self
            .window_handle
            .update(cx, |_, window, _| window.resize(target))
            .is_ok();
        if resized {
            self.schedule_mini_restore_timeout(cx, generation);
        } else {
            self.mini_restore_target = None;
            self.mini_normal_size = None;
            self.mini_generation = self.mini_generation.wrapping_add(1);
        }
        cx.notify();
    }

    fn set_mini_mode(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.mini_mode == enabled {
            return;
        }
        if enabled {
            if !window_is_floating(window) {
                self.notify_error("请先恢复普通窗口", cx);
                return;
            }
            self.close_login(cx);
            if self.cover_backdrop_expanded {
                self.set_cover_backdrop_expanded(false, window, cx);
            }
            self.account_menu_open = false;
            self.quality_menu_open = false;
            let normal = if self.mini_restore_target.is_some() {
                self.restore_normal_size(cx)
            } else {
                let viewport = window.viewport_size();
                if viewport.width > px(0.) && viewport.height > px(0.) {
                    viewport
                } else {
                    crate::initial_window_size(self.window_size(cx), cx)
                }
            };
            self.mini_normal_size = Some(normal);
            self.save_normal_window_size(normal, cx);
            self.mini_generation = self.mini_generation.wrapping_add(1);
            self.mini_restore_target = None;
            self.mini_mode = true;
            self.mini_queue_expanded = false;
            self.mini_collapsed_size = Some(size(px(MINI_WINDOW_WIDTH), px(MINI_WINDOW_HEIGHT)));
            self.mini_expanded_width = None;
            self.mini_queue_snapshot = None;
            self.mini_queue_snapshot_key = None;
            self.mini_scroll_to_current = false;
            self.root_focus.focus(window, cx);
            window.resize(size(px(MINI_WINDOW_WIDTH), px(MINI_WINDOW_HEIGHT)));
            cx.notify();
        } else {
            self.start_normal_restore(window, cx);
        }
    }

    fn mini_queue_available_height(&self, window: &Window) -> Pixels {
        let viewport_height = window.viewport_size().height;
        let collapsed_height = self
            .mini_collapsed_size
            .map_or(px(MINI_WINDOW_HEIGHT), |size| size.height);
        let player_height = mini_player_height(viewport_height, collapsed_height);
        (viewport_height - px(MINI_VERTICAL_PADDING) - player_height - px(MINI_QUEUE_GAP))
            .max(px(0.))
    }

    fn collapse_mini_queue(&mut self, window: &mut Window, cx: &mut Context<Self>, prompt: bool) {
        let base = self
            .mini_collapsed_size
            .unwrap_or_else(|| size(px(MINI_WINDOW_WIDTH), px(MINI_WINDOW_HEIGHT)));
        let width = self
            .mini_expanded_width
            .filter(|width| *width > px(0.))
            .unwrap_or(base.width);
        let target = size(width, base.height);
        self.mini_queue_expanded = false;
        self.mini_collapsed_size = Some(target);
        self.mini_expanded_width = None;
        self.mini_queue_snapshot = None;
        self.mini_queue_snapshot_key = None;
        self.mini_scroll_to_current = false;
        self.mini_generation = self.mini_generation.wrapping_add(1);
        window.resize(target);
        if self.mini_mode {
            self.mini_queue_button_focus.focus(window, cx);
        }
        if prompt {
            self.notify_error("窗口可用空间不足，请移动窗口后重试", cx);
        }
        cx.notify();
    }

    fn toggle_mini_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mini_mode {
            return;
        }
        if self.mini_queue_expanded {
            self.collapse_mini_queue(window, cx, false);
            return;
        }
        let base = self
            .mini_collapsed_size
            .unwrap_or_else(|| size(px(MINI_WINDOW_WIDTH), px(MINI_WINDOW_HEIGHT)));
        self.mini_queue_expanded = true;
        self.mini_collapsed_size = Some(base);
        self.mini_expanded_width = Some(base.width);
        self.mini_queue_snapshot = None;
        self.mini_queue_snapshot_key = None;
        self.mini_scroll_to_current = true;
        self.mini_generation = self.mini_generation.wrapping_add(1);
        let generation = self.mini_generation;
        window.resize(size(
            base.width,
            base.height + px(MINI_QUEUE_PANEL_HEIGHT + MINI_QUEUE_GAP),
        ));
        self.schedule_mini_expand_timeout(window, cx, generation);
        cx.notify();
    }

    fn mini_lyric_lines(
        &self,
        mid: &str,
        position: Duration,
        cx: &App,
    ) -> (String, Option<String>, bool) {
        let cache = self.lyrics.read(cx);
        if let Some(lyrics) = cache.adopted.get(mid) {
            let lines = &lyrics.parsed.lines;
            if lines.is_empty() {
                return ("暂无歌词".to_owned(), None, false);
            }
            let active = lyrics.parsed.active_index(position);
            let index = active.unwrap_or(0).min(lines.len() - 1);
            let line = &lines[index];
            let secondary = line
                .translation
                .clone()
                .filter(|text| !text.trim().is_empty())
                .or_else(|| {
                    lines
                        .get(index + 1)
                        .map(|line| line.text.clone())
                        .filter(|text| !text.trim().is_empty())
                });
            return (line.text.clone(), secondary, active.is_some());
        }
        if cache.loading.contains(mid) {
            ("歌词加载中…".to_owned(), None, false)
        } else if cache.errors.contains_key(mid) {
            ("歌词加载失败".to_owned(), None, false)
        } else {
            ("暂无歌词".to_owned(), None, false)
        }
    }

    fn render_mini(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let client_decorations = matches!(window.window_decorations(), Decorations::Client { .. });
        let viewport_height = window.viewport_size().height;
        let collapsed_height = self
            .mini_collapsed_size
            .map_or(px(MINI_WINDOW_HEIGHT), |size| size.height);
        let player_height = mini_player_height(viewport_height, collapsed_height);
        let queue_height = if self.mini_queue_expanded {
            (viewport_height - px(MINI_VERTICAL_PADDING) - player_height - px(MINI_QUEUE_GAP))
                .max(px(0.))
                .min(px(MINI_QUEUE_PANEL_HEIGHT))
        } else {
            px(0.)
        };
        let (
            track,
            loading,
            show_pause,
            position,
            current_index,
            loading_index,
            queue_generation,
            queue_len,
        ) = {
            let state = &self.playback.read(cx).state;
            let track = state.track().cloned();
            let loading = state.load.track.is_some();
            let show_pause = if loading {
                state.load.autoplay
            } else {
                state.is_advancing()
            };
            let position = if state.started && !loading {
                state
                    .audio
                    .as_deref()
                    .map_or(state.position, |audio| audio.position())
            } else {
                state.position
            };
            (
                track,
                loading,
                show_pause,
                position,
                state.current_track,
                state.load.track,
                state.queue_generation,
                state.queue.as_ref().map_or(0, |queue| queue.tracks.len()),
            )
        };
        if self.mini_queue_expanded {
            let key = (queue_generation, queue_len);
            if self.mini_queue_snapshot.is_none() || self.mini_queue_snapshot_key != Some(key) {
                let tracks = self
                    .playback
                    .read(cx)
                    .state
                    .queue
                    .as_ref()
                    .map(|queue| queue.tracks.clone())
                    .unwrap_or_default();
                self.mini_queue_snapshot = Some(Rc::new(tracks));
                self.mini_queue_snapshot_key = Some(key);
            }
        } else {
            self.mini_queue_snapshot = None;
            self.mini_queue_snapshot_key = None;
        }
        if self.mini_queue_expanded && self.mini_scroll_to_current {
            let valid_current = current_index.filter(|index| *index < queue_len);
            if queue_len > 0 {
                let target = valid_current.unwrap_or(0);
                let strategy = if valid_current.is_some() {
                    ScrollStrategy::Center
                } else {
                    ScrollStrategy::Top
                };
                self.mini_queue_scroll.scroll_to_item(target, strategy);
            }
            self.mini_scroll_to_current = false;
        }

        let has_track = track.is_some();
        let browsed_empty = self
            .browser
            .read(cx)
            .track_table
            .read(cx)
            .delegate()
            .tracks()
            .is_empty();
        let (lyric_text, lyric_secondary, lyric_active) = match track.as_ref() {
            Some(track) => self.mini_lyric_lines(&track.mid, position, cx),
            None => (
                "尚未播放".to_owned(),
                Some("选择歌曲开始播放".to_owned()),
                false,
            ),
        };
        let title_text = match track.as_ref() {
            Some(track) if !track.artists.trim().is_empty() => {
                format!("{} - {}", track.title, track.artists)
            }
            Some(track) => track.title.clone(),
            None => "Cadence".to_owned(),
        };
        let palette = self.preferences.read(cx).color_theme.palette();
        let icon_foreground = palette.foreground;
        let icon_accent = palette.primary;
        let primary_foreground = palette.primary_foreground;
        let muted = theme.muted_foreground;
        let secondary_foreground = theme.secondary_foreground;
        let queue_hover_bg = theme.muted.opacity(0.6);
        let queue_focus_bg = theme.muted;

        let queue_button = div()
            .id("mini-queue-toggle")
            .track_focus(&self.mini_queue_button_focus)
            .tab_index(0)
            .role(Role::Button)
            .aria_label("播放队列")
            .aria_expanded(self.mini_queue_expanded)
            .size(px(30.))
            .flex_shrink_0()
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(self.mini_queue_expanded, |this| this.bg(theme.muted))
            .hover(move |style| style.bg(queue_hover_bg))
            .focus(move |style| style.bg(queue_focus_bg))
            .child(div().w(px(20.)).flex().justify_center().child(media_icon(
                MediaIcon::Playlist,
                if self.mini_queue_expanded {
                    icon_accent
                } else {
                    icon_foreground
                },
                px(17.),
            )))
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_mini_queue(window, cx);
            }));
        let exit_button = Button::new("mini-mode-exit")
            .ghost()
            .rounded(px(8.))
            .size(px(30.))
            .p_0()
            .tooltip("退出迷你模式")
            .accessibility_label("退出迷你模式")
            .child(div().w(px(20.)).flex().justify_center().child(media_icon(
                MediaIcon::WindowRestore,
                icon_foreground,
                px(16.),
            )))
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mini_mode(false, window, cx);
            }));

        let title_strip = div()
            .id("mini-title-strip")
            .min_w_0()
            .w_full()
            .h(px(30.))
            .flex()
            .items_center()
            .when(client_decorations, |this| {
                this.on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.start_window_move();
                })
            })
            .child(
                div()
                    .id("mini-track-title")
                    .w_full()
                    .truncate()
                    .font_medium()
                    .text_sm()
                    .child(title_text),
            );

        let rem_size = window.rem_size();
        let lyric_layout = mini_lyric_layout(
            viewport_height,
            collapsed_height,
            rem_size,
            lyric_secondary.is_some(),
        );
        let lyric_gap = px(2.);
        let mut lyric_group = v_flex()
            .flex_shrink_0()
            .w_full()
            .items_center()
            .justify_center()
            .gap(lyric_gap)
            .child(
                div()
                    .id("mini-lyric-active")
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_sm()
                    .line_height(lyric_layout.active_line_height)
                    .text_color(if lyric_active {
                        theme.foreground
                    } else {
                        muted
                    })
                    .child(lyric_text),
            );
        if lyric_layout.show_secondary
            && let Some(text) = lyric_secondary
        {
            lyric_group = lyric_group.child(
                div()
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_xs()
                    .line_height(lyric_layout.secondary_line_height)
                    .text_color(muted)
                    .child(text),
            );
        }
        let lyrics_area = v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .pb(px(MINI_LYRIC_BOTTOM_SAFETY));
        let lyrics_area = if lyric_layout.mounted {
            lyrics_area.child(lyric_group)
        } else {
            lyrics_area
        };

        let controls_row = h_flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(16.))
            .child(
                Button::new("mini-previous")
                    .ghost()
                    .rounded(px(999.))
                    .size(px(34.))
                    .p_0()
                    .tooltip("上一首")
                    .disabled(!has_track || loading)
                    .child(div().w(px(22.)).flex().justify_center().child(media_icon(
                        MediaIcon::SkipBack,
                        icon_foreground,
                        px(17.),
                    )))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.handle_player_action(&PlayerAction::Previous, window, cx);
                    })),
            )
            .child(
                Button::new("mini-play-pause")
                    .primary()
                    .rounded(px(999.))
                    .size(px(40.))
                    .p_0()
                    .tooltip(if show_pause { "暂停" } else { "播放" })
                    .when(loading, |button| button.bg(theme.button_primary))
                    .disabled(loading || (!has_track && browsed_empty))
                    .child(media_icon(
                        if show_pause {
                            MediaIcon::Pause
                        } else {
                            MediaIcon::Play
                        },
                        primary_foreground,
                        px(18.),
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.handle_player_action(&PlayerAction::TogglePlayback, window, cx);
                    })),
            )
            .child(
                Button::new("mini-next")
                    .ghost()
                    .rounded(px(999.))
                    .size(px(34.))
                    .p_0()
                    .tooltip("下一首")
                    .disabled(!has_track || loading)
                    .child(div().w(px(22.)).flex().justify_center().child(media_icon(
                        MediaIcon::SkipForward,
                        icon_foreground,
                        px(17.),
                    )))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.handle_player_action(&PlayerAction::Next, window, cx);
                    })),
            );

        let top_row = h_flex()
            .w_full()
            .h(px(40.))
            .flex_shrink_0()
            .items_center()
            .gap(px(6.))
            .child(div().flex_1().min_w_0().child(title_strip))
            .child(controls_row)
            .child(
                h_flex()
                    .flex_1()
                    .justify_end()
                    .gap(px(6.))
                    .child(queue_button)
                    .child(exit_button),
            );

        let queue_panel = if self.mini_queue_expanded && queue_height > px(0.) {
            let body: AnyElement = if queue_len == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(secondary_foreground)
                    .child("播放队列为空")
                    .into_any_element()
            } else if let Some(snapshot) = self.mini_queue_snapshot.as_ref() {
                let tracks = Rc::clone(snapshot);
                let playback = self.playback.clone();
                let scroll_handle = self.mini_queue_scroll.clone();
                let foreground = theme.foreground;
                let secondary_foreground = theme.secondary_foreground;
                let primary = theme.primary;
                let transparent = theme.transparent;
                uniform_list(
                    ("mini-queue-list", queue_generation),
                    queue_len,
                    move |range, _window, cx| {
                        range
                            .filter_map(|index| {
                                let track = tracks.get(index)?;
                                let selected = current_index == Some(index);
                                let loading_row = loading_index == Some(index);
                                let mid = track.mid.clone();
                                let title = track.title.clone();
                                let artists = track.artists.clone();
                                let duration = if track.duration_seconds == 0 {
                                    "—".to_owned()
                                } else {
                                    format_duration(track.duration_seconds)
                                };
                                let mut label = if artists.trim().is_empty() {
                                    title.clone()
                                } else {
                                    format!("{title} - {artists}")
                                };
                                if track.duration_seconds > 0 {
                                    label.push_str(&format!(" · {duration}"));
                                }
                                let row_variant = ButtonCustomVariant::new(cx)
                                    .color(if selected {
                                        // ButtonCustomVariant 把常态底色按 20% 混合，反算得到 0.14。
                                        primary.alpha(0.7)
                                    } else {
                                        transparent
                                    })
                                    .foreground(foreground)
                                    .hover(if selected {
                                        primary.alpha(0.20)
                                    } else {
                                        foreground.alpha(0.08)
                                    })
                                    .active(if selected {
                                        primary.alpha(0.24)
                                    } else {
                                        foreground.alpha(0.12)
                                    })
                                    .shadow(false);
                                let playback = playback.clone();
                                Some(
                                    Button::new(("mini-queue-row", index))
                                        .custom(row_variant)
                                        .rounded(px(6.))
                                        .w_full()
                                        .h(px(34.))
                                        .p_0()
                                        .px(px(8.))
                                        .tooltip(label.clone())
                                        .accessibility_label(label)
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .w(px(14.))
                                                        .flex_shrink_0()
                                                        .flex()
                                                        .justify_center()
                                                        .when(loading_row, |this| {
                                                            this.child(media_icon(
                                                                MediaIcon::Loading,
                                                                icon_accent,
                                                                px(12.),
                                                            ))
                                                        })
                                                        .when(!loading_row && selected, |this| {
                                                            this.child(media_icon(
                                                                MediaIcon::Play,
                                                                icon_accent,
                                                                px(12.),
                                                            ))
                                                        }),
                                                )
                                                .child(
                                                    h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(14.))
                                                                .line_height(px(20.))
                                                                .when(selected, |this| {
                                                                    this.font_medium()
                                                                })
                                                                .text_color(foreground)
                                                                .child(title),
                                                        )
                                                        .when(!artists.trim().is_empty(), |this| {
                                                            this.child(
                                                                div()
                                                                    .min_w_0()
                                                                    .max_w(relative(0.38))
                                                                    .flex_shrink_0()
                                                                    .truncate()
                                                                    .text_size(px(12.))
                                                                    .line_height(px(18.))
                                                                    .text_color(
                                                                        secondary_foreground,
                                                                    )
                                                                    .child(artists),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    h_flex()
                                                        .w(px(52.))
                                                        .flex_shrink_0()
                                                        .justify_end()
                                                        .text_size(px(12.))
                                                        .line_height(px(18.))
                                                        .text_color(secondary_foreground)
                                                        .child(
                                                            div()
                                                                .w_full()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_right()
                                                                .child(duration),
                                                        ),
                                                ),
                                        )
                                        .on_click(move |_, _, cx| {
                                            let mid = mid.clone();
                                            playback.update(cx, |playback, cx| {
                                                let Some(index) =
                                                    playback.state.queue.as_ref().and_then(
                                                        |queue| {
                                                            queue
                                                                .tracks
                                                                .iter()
                                                                .position(|track| track.mid == mid)
                                                        },
                                                    )
                                                else {
                                                    return;
                                                };
                                                if playback.state.current_track == Some(index) {
                                                    return;
                                                }
                                                playback.start_playback(
                                                    index,
                                                    Duration::ZERO,
                                                    None,
                                                    true,
                                                    cx,
                                                );
                                            });
                                        }),
                                )
                            })
                            .collect::<Vec<_>>()
                    },
                )
                .track_scroll(&scroll_handle)
                .w_full()
                .flex_1()
                .min_h_0()
                .into_any_element()
            } else {
                div().into_any_element()
            };
            Some(
                v_flex()
                    .w_full()
                    .h(queue_height)
                    .flex_shrink_0()
                    .p_0()
                    .py(px(3.))
                    .child(body),
            )
        } else {
            None
        };

        let root = v_flex()
            .relative()
            .size_full()
            .rounded(px(WINDOW_CORNER_RADIUS))
            .image_cache(self.image_cache.clone())
            .font(self.preferences.read(cx).fonts.ui.clone())
            .bg(theme.background)
            .text_color(theme.foreground)
            .pt(px(MINI_BOTTOM_PADDING))
            .pb(px(MINI_BOTTOM_PADDING));
        let mut column = v_flex()
            .w_full()
            .max_w(px(MINI_WINDOW_WIDTH))
            .mx_auto()
            .px(px(12.))
            .child(
                v_flex()
                    .w_full()
                    .h(player_height)
                    .flex_shrink_0()
                    .gap(px(4.))
                    .child(top_row)
                    .child(lyrics_area),
            );
        if let Some(panel) = queue_panel {
            column = column.child(
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .child(div().w_full().h(px(1.)))
                    .child(div().w_full().h(px(1.)).bg(theme.foreground.alpha(0.18)))
                    .child(div().w_full().h(px(2.)))
                    .child(panel),
            );
        }
        root.child(column).into_any_element()
    }

    fn render_main(
        &mut self,
        expansion_progress: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.mini_mode {
            return self.render_mini(window, cx);
        }
        let theme = cx.theme().clone();
        let client_decorations = matches!(window.window_decorations(), Decorations::Client { .. });
        let popover_open = self.account_menu_open || self.quality_menu_open;
        self.browser.update(cx, |browser, cx| {
            if browser.account_menu_open != self.account_menu_open {
                browser.account_menu_open = self.account_menu_open;
                cx.notify();
            }
        });
        v_flex()
            .relative()
            .size_full()
            .rounded(px(WINDOW_CORNER_RADIUS))
            .image_cache(self.image_cache.clone())
            .font(self.preferences.read(cx).fonts.ui.clone())
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(if self.cover_backdrop_fully_expanded {
                div().flex_1().min_h_0().into_any_element()
            } else {
                browser::browsing_area(&self.browser, window, cx)
            })
            .child(self.render_lyrics_layer(expansion_progress, window, cx))
            .child(self.render_player_bar(window, cx))
            .when(popover_open, |this| {
                this.child(
                    deferred(
                        div()
                            .id("popover-dismiss-layer")
                            .absolute()
                            .inset_0()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.dismiss_popovers(cx);
                                }),
                            ),
                    )
                    .with_priority(5),
                )
            })
            .when(self.login_panel_open, |this| {
                this.child(
                    deferred(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom(px(PLAYER_BAR_HEIGHT + 10.))
                            .flex()
                            .justify_center()
                            .px_4()
                            .child(self.render_login(window, cx)),
                    )
                    .with_priority(15),
                )
            })
            .when(client_decorations, |this| {
                this.child(deferred(self.render_window_controls(window, cx)).with_priority(20))
            })
            .into_any_element()
    }
}

impl Render for CadenceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.focused(cx).is_none() {
            self.root_focus.focus(window, cx);
        }
        if (self.cover_backdrop_visible || self.mini_mode)
            && self.playback.read(cx).state.is_advancing()
        {
            self.playback.update(cx, |playback, _| {
                playback.state.position = playback
                    .state
                    .audio
                    .as_deref()
                    .map(AudioPlayer::position)
                    .unwrap_or_default();
            });
        }

        let expansion_progress = self.lyrics_expansion_progress(window, cx);
        self.sync_lyrics_view(cx);
        // 自己持有通知列表，使其继续位于歌词之上、延后绘制的菜单之下。
        let notification_layer = div()
            .absolute()
            .top_0()
            .left(px(-42.))
            .size_full()
            .child(self.notifications.clone());
        let content = div()
            .relative()
            .size_full()
            .child(self.render_main(expansion_progress, window, cx))
            .child(notification_layer)
            .into_any_element();
        div()
            .relative()
            .size_full()
            .track_focus(&self.root_focus)
            .child(self.render_background(cx))
            .child(content)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if handle_root_key_down(event, this.mini_mode, true, window, cx) {
                    this.handle_player_action(&PlayerAction::TogglePlayback, window, cx);
                }
            }))
            .into_any_element()
    }
}
