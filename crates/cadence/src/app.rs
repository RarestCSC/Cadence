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
mod settings;
mod xiaoyue;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cadence_api::ProtocolClient;
use gpui::{prelude::*, *};
use gpui_base::motion::{Transition, transition};
use gpui_component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, Theme, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    notification::{Notification, NotificationList},
    v_flex,
};

use self::{
    account::{Account, AccountEvent, AccountState},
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
const MINI_WINDOW_HEIGHT: f32 = 196.;
const MINI_QUEUE_PANEL_HEIGHT: f32 = 176.;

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
    mini_queue_scroll: ScrollHandle,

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
        let protocol_client = match ProtocolClient::new_with_cdn_cache(cdn_cache) {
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
                cx,
            )
        });
        let subscriptions = vec![
            cx.observe(&browser, |_, _, cx| cx.notify()),
            cx.subscribe(&browser, |this, _, event: &BrowserEvent, cx| {
                match event {
                    BrowserEvent::ToggleAccountMenu => {
                        this.account_menu_open = !this.account_menu_open;
                        this.quality_menu_open = false;
                    }
                    BrowserEvent::CloseAccountMenu => this.account_menu_open = false,
                    BrowserEvent::Logout => this.logout(cx),
                    BrowserEvent::Error(message) => this.notify_error(message.clone(), cx),
                }
                cx.notify();
            }),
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
            mini_queue_scroll: ScrollHandle::new(),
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
                    return;
                }
                let size = window.window_bounds().get_bounds().size;
                let width = f32::from(size.width).round() as u32;
                let height = f32::from(size.height).round() as u32;
                if width > 0 && height > 0 {
                    {
                        let value = Some(PersistedWindowSize { width, height });
                        this.preferences.update(cx, |preferences, _| {
                            preferences.settings.window_size = value;
                        });
                    }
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
            PlaybackEvent::PlayBrowsedTrack | PlaybackEvent::PlaylistLoaded(_) => {}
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

    fn render_window_controls(&self, window: &mut Window, _cx: &mut Context<Self>) -> AnyElement {
        let glyph = hsla(0., 0., 0., 0.55);
        let dot = |id: &'static str, color: Hsla, icon: MediaIcon, action: fn(&mut Window)| {
            div()
                .id(id)
                .size(px(24.))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, _| action(window))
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
                |window| window.remove_window(),
            ))
            .child(dot(
                "window-minimize",
                rgb(0xfebc2e).into(),
                MediaIcon::WindowMinimize,
                |window| window.minimize_window(),
            ))
            .child(dot(
                "window-maximize",
                rgb(0x28c840).into(),
                if window.is_maximized() {
                    MediaIcon::WindowRestore
                } else {
                    MediaIcon::WindowMaximize
                },
                |window| window.zoom_window(),
            ))
            .into_any_element()
    }

    fn set_mini_mode(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.mini_mode == enabled {
            return;
        }
        if enabled {
            if self.account.read(cx).state != AccountState::SignedIn {
                return;
            }
            if self.cover_backdrop_expanded {
                self.set_cover_backdrop_expanded(false, window, cx);
            }
            self.account_menu_open = false;
            self.quality_menu_open = false;
            let bounds = window.window_bounds().get_bounds();
            self.mini_normal_size = Some(bounds.size);
            self.mini_mode = true;
            self.mini_queue_expanded = false;
            window.resize(size(px(MINI_WINDOW_WIDTH), px(MINI_WINDOW_HEIGHT)));
        } else {
            self.mini_mode = false;
            self.mini_queue_expanded = false;
            let normal = self
                .mini_normal_size
                .take()
                .unwrap_or_else(|| size(px(1080.), px(680.)));
            window.resize(normal);
        }
        cx.notify();
    }

    fn toggle_mini_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mini_mode {
            return;
        }
        self.mini_queue_expanded = !self.mini_queue_expanded;
        let height = if self.mini_queue_expanded {
            MINI_WINDOW_HEIGHT + MINI_QUEUE_PANEL_HEIGHT + 4.
        } else {
            MINI_WINDOW_HEIGHT
        };
        window.resize(size(px(MINI_WINDOW_WIDTH), px(height)));
        cx.notify();
    }

    fn mini_lyric_lines(
        &self,
        mid: &str,
        position: Duration,
        cx: &App,
    ) -> (String, Option<String>) {
        let cache = self.lyrics.read(cx);
        if let Some(lyrics) = cache.adopted.get(mid) {
            let lines = &lyrics.parsed.lines;
            if lines.is_empty() {
                return ("暂无歌词".to_owned(), None);
            }
            let index = lyrics
                .parsed
                .active_index(position)
                .unwrap_or(0)
                .min(lines.len() - 1);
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
            return (line.text.clone(), secondary);
        }
        if cache.loading.contains(mid) {
            ("歌词加载中…".to_owned(), None)
        } else {
            ("暂无歌词".to_owned(), None)
        }
    }

    fn render_mini(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let client_decorations = matches!(window.window_decorations(), Decorations::Client { .. });
        let (track, loading, show_pause, position, tracks, current_index) = {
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
                state
                    .queue
                    .as_ref()
                    .map(|queue| queue.tracks.clone())
                    .unwrap_or_default(),
                state.current_track,
            )
        };
        let has_track = track.is_some();
        let browsed_empty = self
            .browser
            .read(cx)
            .track_table
            .read(cx)
            .delegate()
            .tracks()
            .is_empty();
        let (lyric_text, lyric_secondary) = match track.as_ref() {
            Some(track) => self.mini_lyric_lines(&track.mid, position, cx),
            None => ("尚未播放".to_owned(), Some("选择歌曲开始播放".to_owned())),
        };
        let title_text = track
            .as_ref()
            .map(|track| track.title.clone())
            .unwrap_or_else(|| "Cadence".to_owned());
        let artist_text = track
            .as_ref()
            .map(|track| track.artists.clone())
            .unwrap_or_default();
        let palette = self.preferences.read(cx).color_theme.palette();
        let icon_foreground = palette.foreground;
        let icon_accent = palette.primary;
        let primary_foreground = palette.primary_foreground;
        let muted = theme.muted_foreground;
        let active_row_bg = theme.muted;
        let hover_row_bg = theme.muted.opacity(0.6);

        let queue_button = Button::new("mini-queue-toggle")
            .ghost()
            .rounded(px(8.))
            .size(px(30.))
            .p_0()
            .tooltip(if self.mini_queue_expanded {
                "收起播放队列"
            } else {
                "播放队列"
            })
            .when(self.mini_queue_expanded, |button| button.bg(theme.muted))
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
            .child(div().w(px(20.)).flex().justify_center().child(media_icon(
                MediaIcon::WindowRestore,
                icon_foreground,
                px(16.),
            )))
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mini_mode(false, window, cx);
            }));

        let top_row = h_flex()
            .w_full()
            .items_center()
            .gap(px(6.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(1.))
                    .child(
                        div()
                            .id("mini-track-title")
                            .w_full()
                            .truncate()
                            .font_medium()
                            .text_sm()
                            .child(title_text),
                    )
                    .when(!artist_text.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .truncate()
                                .text_xs()
                                .text_color(muted)
                                .child(artist_text),
                        )
                    }),
            )
            .child(queue_button)
            .child(exit_button);

        let lyrics_area = v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .gap(px(4.))
            .child(
                div()
                    .id("mini-lyric-active")
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_sm()
                    .text_color(if has_track { theme.foreground } else { muted })
                    .child(lyric_text),
            )
            .when_some(lyric_secondary, |this, text| {
                this.child(
                    div()
                        .w_full()
                        .text_center()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(text),
                )
            });

        let controls_row = h_flex()
            .w_full()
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

        let queue_panel = self.mini_queue_expanded.then(|| {
            let body: AnyElement = if tracks.is_empty() {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(muted)
                    .child("播放队列为空")
                    .into_any_element()
            } else {
                let rows = tracks
                    .iter()
                    .enumerate()
                    .map(|(index, track)| {
                        let selected = current_index == Some(index);
                        let title = track.title.clone();
                        let artists = track.artists.clone();
                        div()
                            .id(format!("mini-queue-row-{index}"))
                            .w_full()
                            .h(px(28.))
                            .px(px(8.))
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .cursor_pointer()
                            .when(selected, |this| this.bg(active_row_bg))
                            .hover(move |style| style.bg(hover_row_bg))
                            .child(div().flex_1().min_w_0().truncate().text_sm().child(title))
                            .child(
                                div()
                                    .max_w(px(120.))
                                    .truncate()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(artists),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.playback.update(cx, |playback, cx| {
                                    playback.start_playback(index, Duration::ZERO, None, true, cx);
                                });
                                cx.notify();
                            }))
                    })
                    .collect::<Vec<_>>();
                v_flex()
                    .id("mini-queue-list")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.mini_queue_scroll)
                    .children(rows)
                    .into_any_element()
            };
            v_flex()
                .w_full()
                .h(px(MINI_QUEUE_PANEL_HEIGHT))
                .flex_shrink_0()
                .rounded(px(8.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.group_box)
                .p_1()
                .child(body)
        });

        let root = v_flex()
            .relative()
            .size_full()
            .rounded(px(WINDOW_CORNER_RADIUS))
            .image_cache(self.image_cache.clone())
            .font(self.preferences.read(cx).fonts.ui.clone())
            .bg(theme.background)
            .text_color(theme.foreground)
            .pt(if client_decorations { px(34.) } else { px(8.) })
            .px(px(12.))
            .pb(px(8.))
            .gap(px(6.))
            .child(top_row)
            .child(lyrics_area)
            .child(controls_row);
        let root = if let Some(panel) = queue_panel {
            root.child(panel)
        } else {
            root
        };
        root.when(client_decorations, |this| {
            this.child(deferred(self.render_window_controls(window, cx)).with_priority(20))
        })
        .into_any_element()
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
            .when(client_decorations, |this| {
                this.child(deferred(self.render_window_controls(window, cx)).with_priority(20))
            })
            .into_any_element()
    }
}

impl Render for CadenceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let content = if self.account.read(cx).state == AccountState::SignedIn {
            div()
                .relative()
                .size_full()
                .child(self.render_main(expansion_progress, window, cx))
                .child(notification_layer)
                .into_any_element()
        } else {
            let client_decorations =
                matches!(window.window_decorations(), Decorations::Client { .. });
            div()
                .relative()
                .size_full()
                .child(self.render_login(window, cx))
                .child(notification_layer)
                .when(client_decorations, |this| {
                    this.child(deferred(self.render_window_controls(window, cx)).with_priority(20))
                })
                .into_any_element()
        };
        div()
            .relative()
            .size_full()
            .child(self.render_background(cx))
            .child(content)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.is_held
                    || event.keystroke.key != "space"
                    || event.keystroke.modifiers.modified()
                    || this.account.read(cx).state != AccountState::SignedIn
                    || window.has_focused_input(cx)
                {
                    return;
                }
                this.handle_player_action(&PlayerAction::TogglePlayback, window, cx);
                cx.stop_propagation();
            }))
            .into_any_element()
    }
}
