//! 设置页面及偏好的即时生效；序列化格式、默认值和磁盘保存由 crate::settings 管理。

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context as _;
use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
use cadence_api::Quality;
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, Selectable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, MaskPattern, NumberInput, NumberInputEvent},
    scroll::ScrollableElement as _,
    v_flex,
};

use super::preferences::Preferences;
use super::{CadenceView, page_horizontal_padding};
use crate::cache::audio_cache_limit_bytes;
use crate::design;
use crate::runtime::RUNTIME;
use crate::settings::{
    AppSettings, ColorThemeMode, FrameRate, LyricTransition, LyricTransitionCurve,
    LyricTransitionStyle, MAX_BACKGROUND_BLUR, MAX_IMAGE_CACHE_CAPACITY, MAX_LYRIC_SCALE_PERCENT,
    MAX_NAVIGATION_HISTORY_LIMIT, MIN_SCALE_PERCENT, SearchMode, TrayIconStyle, WindowDecoration,
    default_lyric_font_families, default_monospace_font_families, default_ui_font_families,
    parse_font_families,
};
use crate::source::SourceScript;

struct SettingsInputs {
    source_url: Entity<InputState>,
    ui_font: Entity<InputState>,
    monospace_font: Entity<InputState>,
    lyric_font: Entity<InputState>,
    audio_cache_limit: Entity<InputState>,
    image_cache_capacity: Entity<InputState>,
    navigation_history_limit: Entity<InputState>,
    lyric_font_scale: Entity<InputState>,
    lyric_transition_duration: Entity<InputState>,
    lyric_line_spacing: Entity<InputState>,
    lyric_background_min_overlay: Entity<InputState>,
    lyric_background_chroma: Entity<InputState>,
    lyric_background_contrast: Entity<InputState>,
    background_blur: Entity<InputState>,
    background_opacity: Entity<InputState>,
}

impl SettingsInputs {
    fn new(settings: &AppSettings, window: &mut Window, cx: &mut App) -> Self {
        let ui_font_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.ui_font_families.join(", "))
                .placeholder("例如：Inter, Noto Sans CJK SC")
        });
        let monospace_font_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.monospace_font_families.join(", "))
                .placeholder("例如：JetBrains Mono, Noto Sans Mono")
        });
        let lyric_font_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.lyric_font_families.join(", "))
                .placeholder("例如：LXGW WenKai, Noto Sans CJK JP")
        });
        let audio_cache_limit_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.audio_cache_limit_gb.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<u64>().is_ok_and(|value| value > 0))
                .min(1.)
        });
        let image_cache_capacity_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.image_cache_capacity.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<usize>().is_ok_and(|value| value > 0))
                .min(1.)
        });
        let navigation_history_limit_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.navigation_history_limit.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<usize>().is_ok_and(|value| value > 0))
                .min(1.)
        });
        let scale_input = |value: u32, window: &mut Window, cx: &mut App| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value.to_string())
                    .mask_pattern(MaskPattern::Number {
                        separator: None,
                        fraction: None,
                    })
                    .validate(|value, _| value.parse::<u32>().is_ok())
                    .min(MIN_SCALE_PERCENT as f64)
            })
        };
        let lyric_font_scale_input = scale_input(settings.lyric_font_scale, window, cx);
        let lyric_transition_duration_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.lyric_transition.duration_ms.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<u32>().is_ok())
                .min(1.)
                .max(1000.)
        });
        let lyric_line_spacing_input = scale_input(settings.lyric_line_spacing, window, cx);
        let lyric_background_min_overlay_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.lyric_background_min_overlay_percent.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<u32>().is_ok())
                .min(0.)
                .max(100.)
        });
        let lyric_background_chroma_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.lyric_background_chroma.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: Some(2),
                })
                .validate(|value, _| value.parse::<f32>().is_ok_and(f32::is_finite))
                .min(0.)
                .max(0.4)
        });
        let lyric_background_contrast_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.lyric_background_contrast.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: Some(1),
                })
                .validate(|value, _| value.parse::<f32>().is_ok_and(f32::is_finite))
                .min(1.)
                .max(21.)
        });
        let background_blur_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.background_blur.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<u32>().is_ok())
                .min(0.)
                .max(MAX_BACKGROUND_BLUR as f64)
        });
        let background_opacity_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(settings.background_opacity.to_string())
                .mask_pattern(MaskPattern::Number {
                    separator: None,
                    fraction: None,
                })
                .validate(|value, _| value.parse::<u32>().is_ok())
                .min(0.)
                .max(100.)
        });
        Self {
            source_url: cx.new(|cx| InputState::new(window, cx).placeholder("https://…/source.js")),
            ui_font: ui_font_input,
            monospace_font: monospace_font_input,
            lyric_font: lyric_font_input,
            audio_cache_limit: audio_cache_limit_input,
            image_cache_capacity: image_cache_capacity_input,
            navigation_history_limit: navigation_history_limit_input,
            lyric_font_scale: lyric_font_scale_input,
            lyric_transition_duration: lyric_transition_duration_input,
            lyric_line_spacing: lyric_line_spacing_input,
            lyric_background_min_overlay: lyric_background_min_overlay_input,
            lyric_background_chroma: lyric_background_chroma_input,
            lyric_background_contrast: lyric_background_contrast_input,
            background_blur: background_blur_input,
            background_opacity: background_opacity_input,
        }
    }

    fn set_fonts(
        &self,
        ui: &[String],
        monospace: &[String],
        lyrics: &[String],
        window: &mut Window,
        cx: &mut App,
    ) {
        for (input, families) in [
            (&self.ui_font, ui),
            (&self.monospace_font, monospace),
            (&self.lyric_font, lyrics),
        ] {
            input.update(cx, |input, cx| {
                input.set_value(families.join(", "), window, cx)
            });
        }
    }
}

pub(super) enum SettingsAction {
    ThemeMode(ColorThemeMode),
    PickBackground,
    ClearBackground,
    TrayIcon(TrayIconStyle),
    WindowDecoration(WindowDecoration),
    Quality(Quality),
    SearchMode(SearchMode),
    ImportSourceFile,
    ImportSourceUrl(String),
    SelectSource(String),
    CloseSourceDetail,
    ToggleSource(String),
    DeleteSource(String),
    ProgressRate(FrameRate),
    HighlightRate(FrameRate),
    ScrollRate(FrameRate),
    LyricTransition(LyricTransition),
    AudioCacheLimit(u64),
    ImageCacheCapacity(usize),
    HistoryLimit(usize),
    Scale {
        lyric: u32,
        spacing: u32,
    },
    LyricBackground {
        min_overlay_percent: u32,
        chroma: f32,
        contrast: f32,
    },
    Background {
        blur: u32,
        opacity: u32,
    },
    Fonts {
        ui: Vec<String>,
        monospace: Vec<String>,
        lyrics: Vec<String>,
    },
}

pub(super) struct SettingsPage {
    preferences: Entity<Preferences>,
    settings_inputs: SettingsInputs,
    settings_scroll_handle: ScrollHandle,
    selected_source_id: Option<String>,
    detail_error: Option<String>,
    detail_loading: HashSet<String>,
    detail_scroll_handle: ScrollHandle,
    _preferences_subscription: Subscription,
    _input_subscriptions: Vec<Subscription>,
    #[cfg(test)]
    render_count: usize,
}

impl EventEmitter<SettingsAction> for SettingsPage {}

impl SettingsPage {
    pub(super) fn new(
        preferences: Entity<Preferences>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings_inputs = preferences.update(cx, |preferences, cx| {
            SettingsInputs::new(&preferences.settings, window, cx)
        });
        let subscription = cx.observe(&preferences, |_, _, cx| cx.notify());
        Self {
            preferences,
            settings_inputs,
            settings_scroll_handle: ScrollHandle::new(),
            selected_source_id: None,
            detail_error: None,
            detail_loading: HashSet::new(),
            detail_scroll_handle: ScrollHandle::new(),
            _preferences_subscription: subscription,
            _input_subscriptions: Vec::new(),
            #[cfg(test)]
            render_count: 0,
        }
    }

    pub(super) fn attach_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 窗口重开后替换窗口绑定；输入内容和滚动位置仍由同一个页面实体持有。
        self._input_subscriptions.clear();
        type ApplyNumberSetting = fn(&mut SettingsPage, &mut Window, &mut Context<SettingsPage>);
        let numeric_inputs: [(_, _, _, ApplyNumberSetting); 11] = [
            (
                &self.settings_inputs.audio_cache_limit,
                1.,
                1.,
                Self::apply_audio_cache_limit,
            ),
            (
                &self.settings_inputs.image_cache_capacity,
                1.,
                1.,
                Self::apply_image_cache_capacity,
            ),
            (
                &self.settings_inputs.navigation_history_limit,
                1.,
                1.,
                Self::apply_navigation_history_limit,
            ),
            (
                &self.settings_inputs.lyric_font_scale,
                10.,
                MIN_SCALE_PERCENT as f64,
                Self::apply_scale_settings,
            ),
            (
                &self.settings_inputs.lyric_transition_duration,
                10.,
                1.,
                Self::apply_lyric_transition_duration,
            ),
            (
                &self.settings_inputs.lyric_line_spacing,
                10.,
                MIN_SCALE_PERCENT as f64,
                Self::apply_scale_settings,
            ),
            (
                &self.settings_inputs.lyric_background_min_overlay,
                5.,
                0.,
                Self::apply_lyric_background_settings,
            ),
            (
                &self.settings_inputs.lyric_background_chroma,
                0.01,
                0.,
                Self::apply_lyric_background_settings,
            ),
            (
                &self.settings_inputs.lyric_background_contrast,
                0.1,
                1.,
                Self::apply_lyric_background_settings,
            ),
            (
                &self.settings_inputs.background_blur,
                1.,
                0.,
                Self::apply_background_settings,
            ),
            (
                &self.settings_inputs.background_opacity,
                5.,
                0.,
                Self::apply_background_settings,
            ),
        ];
        for (input, step, min, apply) in numeric_inputs {
            // 内建 step 只发 Change，无法区别于输入草稿；接管 Step 后立即提交。
            input.update(cx, |input, cx| input.set_step(None, window, cx));
            self._input_subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        apply(this, window, cx);
                    }
                },
            ));
            self._input_subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &NumberInputEvent, window, cx| {
                    let NumberInputEvent::Step(action) = event;
                    if let Some(value) = gpui_base::step_value(
                        input.read(cx).value().as_ref(),
                        *action,
                        step,
                        Some(min),
                        None,
                    ) {
                        input.update(cx, |input, cx| input.set_value(value, window, cx));
                        apply(this, window, cx);
                    }
                },
            ));
        }
    }

    fn apply_audio_cache_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.audio_cache_limit_gb;
        let value = self
            .settings_inputs
            .audio_cache_limit
            .read(cx)
            .value()
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(current);
        self.settings_inputs
            .audio_cache_limit
            .update(cx, |input, cx| {
                input.set_value(value.to_string(), window, cx)
            });
        cx.emit(SettingsAction::AudioCacheLimit(value));
    }

    fn apply_lyric_transition_duration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.lyric_transition;
        let duration_ms = self
            .settings_inputs
            .lyric_transition_duration
            .read(cx)
            .value()
            .parse::<u32>()
            .ok()
            .filter(|value| (1..=1000).contains(value))
            .unwrap_or(current.duration_ms);
        self.settings_inputs
            .lyric_transition_duration
            .update(cx, |input, cx| {
                input.set_value(duration_ms.to_string(), window, cx)
            });
        cx.emit(SettingsAction::LyricTransition(LyricTransition {
            duration_ms,
            ..current
        }));
    }

    fn apply_image_cache_capacity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.image_cache_capacity;
        let value = self
            .settings_inputs
            .image_cache_capacity
            .read(cx)
            .value()
            .parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(current)
            .min(MAX_IMAGE_CACHE_CAPACITY);
        self.settings_inputs
            .image_cache_capacity
            .update(cx, |input, cx| {
                input.set_value(value.to_string(), window, cx)
            });
        cx.emit(SettingsAction::ImageCacheCapacity(value));
    }

    fn apply_navigation_history_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.navigation_history_limit;
        let value = self
            .settings_inputs
            .navigation_history_limit
            .read(cx)
            .value()
            .parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(current)
            .min(MAX_NAVIGATION_HISTORY_LIMIT);
        self.settings_inputs
            .navigation_history_limit
            .update(cx, |input, cx| {
                input.set_value(value.to_string(), window, cx)
            });
        cx.emit(SettingsAction::HistoryLimit(value));
    }

    fn apply_scale_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let read = |input: &Entity<InputState>, current: u32, max: u32, cx: &mut Context<Self>| {
            input
                .read(cx)
                .value()
                .parse::<u32>()
                .map_or(current, |value| value.clamp(MIN_SCALE_PERCENT, max))
        };
        let lyric = read(
            &self.settings_inputs.lyric_font_scale,
            self.preferences.read(cx).settings.lyric_font_scale,
            MAX_LYRIC_SCALE_PERCENT,
            cx,
        );
        let spacing = read(
            &self.settings_inputs.lyric_line_spacing,
            self.preferences.read(cx).settings.lyric_line_spacing,
            MAX_LYRIC_SCALE_PERCENT,
            cx,
        );
        for (input, value) in [
            (&self.settings_inputs.lyric_font_scale, lyric),
            (&self.settings_inputs.lyric_line_spacing, spacing),
        ] {
            input.update(cx, |input, cx| {
                input.set_value(value.to_string(), window, cx)
            });
        }
        cx.emit(SettingsAction::Scale { lyric, spacing });
    }

    fn apply_lyric_background_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = &self.preferences.read(cx).settings;
        let min_overlay_percent = self
            .settings_inputs
            .lyric_background_min_overlay
            .read(cx)
            .value()
            .parse::<u32>()
            .unwrap_or(settings.lyric_background_min_overlay_percent)
            .min(100);
        let chroma = self
            .settings_inputs
            .lyric_background_chroma
            .read(cx)
            .value()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())
            .unwrap_or(settings.lyric_background_chroma)
            .clamp(0., 0.4);
        let contrast = self
            .settings_inputs
            .lyric_background_contrast
            .read(cx)
            .value()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())
            .unwrap_or(settings.lyric_background_contrast)
            .clamp(1., 21.);
        for (input, value) in [
            (
                &self.settings_inputs.lyric_background_min_overlay,
                min_overlay_percent.to_string(),
            ),
            (
                &self.settings_inputs.lyric_background_chroma,
                chroma.to_string(),
            ),
            (
                &self.settings_inputs.lyric_background_contrast,
                contrast.to_string(),
            ),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        cx.emit(SettingsAction::LyricBackground {
            min_overlay_percent,
            chroma,
            contrast,
        });
    }

    fn apply_background_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = &self.preferences.read(cx).settings;
        let blur = self
            .settings_inputs
            .background_blur
            .read(cx)
            .value()
            .parse::<u32>()
            .unwrap_or(settings.background_blur)
            .min(MAX_BACKGROUND_BLUR);
        let opacity = self
            .settings_inputs
            .background_opacity
            .read(cx)
            .value()
            .parse::<u32>()
            .unwrap_or(settings.background_opacity)
            .min(100);
        for (input, value) in [
            (&self.settings_inputs.background_blur, blur.to_string()),
            (
                &self.settings_inputs.background_opacity,
                opacity.to_string(),
            ),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        cx.emit(SettingsAction::Background { blur, opacity });
    }

    fn apply_font_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ui = parse_font_families(self.settings_inputs.ui_font.read(cx).value().as_ref());
        let monospace = parse_font_families(
            self.settings_inputs
                .monospace_font
                .read(cx)
                .value()
                .as_ref(),
        );
        let lyrics = parse_font_families(self.settings_inputs.lyric_font.read(cx).value().as_ref());
        let ui = if ui.is_empty() {
            default_ui_font_families()
        } else {
            ui
        };
        let monospace = if monospace.is_empty() {
            default_monospace_font_families()
        } else {
            monospace
        };
        let lyrics = if lyrics.is_empty() {
            default_lyric_font_families()
        } else {
            lyrics
        };
        self.settings_inputs
            .set_fonts(&ui, &monospace, &lyrics, window, cx);
        cx.emit(SettingsAction::Fonts {
            ui,
            monospace,
            lyrics,
        });
    }

    fn reset_font_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 重置按钮只回填输入框；应用/保存仍由用户点击应用字体触发。
        let ui = default_ui_font_families();
        let monospace = default_monospace_font_families();
        let lyrics = default_lyric_font_families();
        self.settings_inputs
            .set_fonts(&ui, &monospace, &lyrics, window, cx);
    }
}

impl SettingsPage {
    pub(super) fn show_source_detail(
        &mut self,
        id: String,
        needs_inspect: bool,
        cx: &mut Context<Self>,
    ) {
        self.selected_source_id = Some(id.clone());
        self.detail_error = None;
        if needs_inspect {
            self.detail_loading.insert(id);
        }
        cx.notify();
    }

    pub(super) fn finish_source_detail_inspect(
        &mut self,
        id: &str,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.detail_loading.remove(id);
        if self.selected_source_id.as_deref() == Some(id) {
            self.detail_error = error;
        }
        cx.notify();
    }

    pub(super) fn close_source_detail_if(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.selected_source_id.as_deref() == Some(id) {
            self.selected_source_id = None;
            self.detail_error = None;
        }
        self.detail_loading.remove(id);
        cx.notify();
    }

    fn render_source_detail(
        &mut self,
        source: SourceScript,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let source_id = source.stable_key();
        let loading = self.detail_loading.contains(&source_id);
        let metadata = source.metadata.clone();
        let text_row = |label: &'static str, value: String| {
            h_flex()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .w(px(96.))
                        .flex_shrink_0()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().text_sm().child(value))
        };
        let metadata_value = |value: &str, fallback: &'static str| {
            if value.trim().is_empty() {
                fallback.to_owned()
            } else {
                value.to_owned()
            }
        };
        let (author, version, description, platforms, supported) = match &metadata {
            Some(metadata) => {
                let platforms = metadata
                    .platforms
                    .iter()
                    .map(|platform| {
                        format!(
                            "{}：接口 {}；声明音质 {}",
                            platform.id,
                            if platform.actions.is_empty() {
                                "未声明".to_owned()
                            } else {
                                platform.actions.join(", ")
                            },
                            if platform.qualitys.is_empty() {
                                "未声明".to_owned()
                            } else {
                                platform.qualitys.join(", ")
                            }
                        )
                    })
                    .collect::<Vec<_>>();
                (
                    metadata_value(&metadata.author, "未提供"),
                    metadata_value(&metadata.version, "未提供"),
                    metadata_value(&metadata.description, "未提供"),
                    if platforms.is_empty() {
                        "未声明平台".to_owned()
                    } else {
                        platforms.join("；")
                    },
                    metadata.cadence_supported,
                )
            }
            None => {
                let status = if loading {
                    "正在后台检查声明（不联网、不改变启用状态）…".to_owned()
                } else if let Some(error) = &self.detail_error {
                    format!("未读取：{error}")
                } else {
                    "未读取".to_owned()
                };
                (
                    status.clone(),
                    status.clone(),
                    status.clone(),
                    status,
                    false,
                )
            }
        };
        let body = v_flex()
            .gap_4()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .child(
                        Button::new("close-source-detail")
                            .label("返回设置")
                            .outline()
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(SettingsAction::CloseSourceDetail)
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(if narrow { px(20.) } else { px(22.) })
                            .font_semibold()
                            .truncate()
                            .child(source.name.clone()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("音源脚本详情；以下为导入时检查到的声明，不代表已验证的在线播放能力。"),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.35))
                    .p_4()
                    .child(text_row("稳定 ID", source_id.clone()))
                    .child(text_row(
                        "启用状态",
                        if source.enabled {
                            "已启用".to_owned()
                        } else {
                            "已禁用".to_owned()
                        },
                    ))
                    .child(text_row("作者", author))
                    .child(text_row("版本", version))
                    .child(text_row("说明", description))
                    .child(text_row("声明平台", platforms))
                    .child(text_row(
                        "Cadence 支持",
                        if supported {
                            "声明包含 tx 平台 musicUrl 与受支持音质，可作为 QQ 音乐播放的 LX 备用取链源".to_owned()
                        } else {
                            "当前 Cadence 仅接入 tx 平台 musicUrl；该脚本声明不能直接用于现有播放链".to_owned()
                        },
                    )),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("detail-toggle-source")
                            .label(if source.enabled { "禁用脚本" } else { "启用脚本" })
                            .outline()
                            .on_click(cx.listener({
                                let id = source_id.clone();
                                move |_, _, _, cx| {
                                    cx.emit(SettingsAction::ToggleSource(id.clone()))
                                }
                            })),
                    )
                    .child(
                        Button::new("detail-delete-source")
                            .label("删除脚本")
                            .ghost()
                            .on_click(cx.listener({
                                let id = source_id.clone();
                                move |_, _, _, cx| {
                                    cx.emit(SettingsAction::DeleteSource(id.clone()))
                                }
                            })),
                    ),
            );
        div()
            .relative()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .id("settings-detail-scroll")
                    .size_full()
                    .track_scroll(&self.detail_scroll_handle)
                    .overflow_y_scroll()
                    .child(
                        h_flex().w_full().items_start().justify_center().child(
                            v_flex()
                                .w_full()
                                .max_w(px(760.))
                                .gap_6()
                                .px(page_horizontal_padding(narrow))
                                .pt_8()
                                .pb_8()
                                .child(body),
                        ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.render_count += 1;
        }
        let narrow = window.viewport_size().width < px(900.);
        let theme = cx.theme().clone();
        let detail_source = self.selected_source_id.as_ref().and_then(|id| {
            self.preferences
                .read(cx)
                .settings
                .source_scripts
                .iter()
                .find(|source| source.stable_key() == *id)
                .cloned()
        });
        if let Some(source) = detail_source {
            return self
                .render_source_detail(source, narrow, cx)
                .into_any_element();
        }
        let settings = &self.preferences.read(cx).settings;
        let font_field = |label: &'static str, detail: &'static str, input: &Entity<InputState>| {
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .items_baseline()
                        .gap_2()
                        .child(div().text_sm().font_medium().child(label))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        ),
                )
                .child(Input::new(input).w_full().h(px(40.)).aria_label(label))
        };
        let number_setting = |label: &'static str,
                              detail: &'static str,
                              input: &Entity<InputState>,
                              suffix: &'static str,
                              divided: bool| {
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_6()
                .when(divided, |this| {
                    this.pt_4().border_t_1().border_color(theme.border)
                })
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().font_medium().child(label))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        ),
                )
                .child(
                    NumberInput::new(input)
                        .flex_none()
                        .w(px(140.))
                        .h(px(40.))
                        .suffix(
                            div()
                                .pr_2()
                                .text_sm()
                                .text_color(theme.secondary_foreground)
                                .child(suffix),
                        ),
                )
        };
        let selected_theme_mode = settings.color_theme_mode;
        let selected_search_mode = settings.search_mode;
        let search_mode_buttons = SearchMode::ALL
            .into_iter()
            .map(|mode| {
                let id = match mode {
                    SearchMode::Auto => "auto",
                    SearchMode::QqOnly => "qq-only",
                    SearchMode::Aggregate => "aggregate",
                };
                Button::new(format!("search-mode-{id}"))
                    .label(mode.label())
                    .ghost()
                    .flex_1()
                    .h(px(38.))
                    .selected(selected_search_mode == mode)
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(SettingsAction::SearchMode(mode))),
                    )
            })
            .collect::<Vec<_>>();
        let search_mode_description = settings.search_mode.description();
        let has_background = settings.background_image.is_some();
        let background_name = settings
            .background_image
            .as_deref()
            .and_then(|path| std::path::Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let theme_mode_buttons = ColorThemeMode::ALL
            .into_iter()
            .map(|mode| {
                Button::new(mode.id())
                    .label(mode.label())
                    .ghost()
                    .flex_1()
                    .h(px(38.))
                    .selected(selected_theme_mode == mode)
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(SettingsAction::ThemeMode(mode))),
                    )
            })
            .collect::<Vec<_>>();
        let selected_tray_icon_style = settings.tray_icon_style;
        let tray_icon_buttons = TrayIconStyle::ALL
            .into_iter()
            .map(|style| {
                Button::new(style.id())
                    .label(style.label())
                    .ghost()
                    .flex_1()
                    .h(px(38.))
                    .selected(selected_tray_icon_style == style)
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(SettingsAction::TrayIcon(style))),
                    )
            })
            .collect::<Vec<_>>();
        let selected_window_decoration = settings.window_decoration;
        let window_decoration_buttons = WindowDecoration::ALL
            .into_iter()
            .map(|decoration| {
                Button::new(decoration.id())
                    .label(decoration.label())
                    .ghost()
                    .flex_1()
                    .h(px(38.))
                    .selected(selected_window_decoration == decoration)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsAction::WindowDecoration(decoration))
                    }))
            })
            .collect::<Vec<_>>();
        let preferred_quality = settings.playback_quality;
        let sources = v_flex()
            .gap_2()
            .pt_4()
            .border_t_1()
            .border_color(theme.border)
            .child(div().font_medium().child("第三方音源脚本"))
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(
                    "可导入并检查 LX 脚本声明；启用后播放时按顺序尝试取链，失败回退 QQ 音乐。",
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Input::new(&self.settings_inputs.source_url)
                            .flex_1()
                            .min_w_0()
                            .aria_label("音源脚本链接"),
                    )
                    .child(
                        Button::new("import-source-url")
                            .label("导入链接")
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let url =
                                    this.settings_inputs.source_url.read(cx).value().to_string();
                                cx.emit(SettingsAction::ImportSourceUrl(url));
                            })),
                    )
                    .child(
                        Button::new("import-source-file")
                            .label("导入文件")
                            .outline()
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(SettingsAction::ImportSourceFile);
                            })),
                    ),
            )
            .children(settings.source_scripts.iter().map(|source| {
                let source_id = source.stable_key();
                let open_id = source_id.clone();
                let toggle_id = source_id.clone();
                let delete_id = source_id.clone();
                h_flex()
                    .gap_2()
                    .child(
                        Button::new(format!("open-source-{source_id}"))
                            .ghost()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(format!(
                                "{} · {}",
                                source.name,
                                if source.enabled {
                                    "已启用"
                                } else {
                                    "已禁用"
                                }
                            )))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(SettingsAction::SelectSource(open_id.clone()));
                            })),
                    )
                    .child(
                        Button::new(format!("toggle-source-{source_id}"))
                            .ghost()
                            .label(if source.enabled { "禁用" } else { "启用" })
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(SettingsAction::ToggleSource(toggle_id.clone()));
                            })),
                    )
                    .child(
                        Button::new(format!("delete-source-{source_id}"))
                            .ghost()
                            .label("删除")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(SettingsAction::DeleteSource(delete_id.clone()));
                            })),
                    )
            }));
        let quality_rows = Quality::ALL
            .chunks(2)
            .map(|row| {
                h_flex()
                    .w_full()
                    .gap_1()
                    .children(row.iter().copied().map(|quality| {
                        Button::new(format!("settings-quality-{}", quality.cache_id()))
                            .label(quality.label())
                            .ghost()
                            .flex_1()
                            .h(px(38.))
                            .selected(preferred_quality == quality)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(SettingsAction::Quality(quality))
                            }))
                    }))
            })
            .collect::<Vec<_>>();
        let selected_progress_frame_rate = settings.progress_frame_rate;
        let progress_frame_rate_buttons = FrameRate::ALL
            .into_iter()
            .map(|frame_rate| {
                Button::new(format!("progress-{}", frame_rate.id()))
                    .label(frame_rate.label())
                    .ghost()
                    .flex_1()
                    .h(px(36.))
                    .selected(selected_progress_frame_rate == frame_rate)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsAction::ProgressRate(frame_rate))
                    }))
            })
            .collect::<Vec<_>>();
        let selected_highlight_frame_rate = self
            .preferences
            .read(cx)
            .settings
            .lyric_highlight_frame_rate;
        let highlight_frame_rate_buttons = FrameRate::ALL
            .into_iter()
            .map(|frame_rate| {
                Button::new(format!("lyrics-highlight-{}", frame_rate.id()))
                    .label(frame_rate.label())
                    .ghost()
                    .flex_1()
                    .h(px(36.))
                    .selected(selected_highlight_frame_rate == frame_rate)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsAction::HighlightRate(frame_rate))
                    }))
            })
            .collect::<Vec<_>>();
        let selected_scroll_frame_rate = settings.lyric_scroll_frame_rate;
        let scroll_frame_rate_buttons = FrameRate::ALL
            .into_iter()
            .map(|frame_rate| {
                Button::new(format!("lyrics-scroll-{}", frame_rate.id()))
                    .label(frame_rate.label())
                    .ghost()
                    .flex_1()
                    .h(px(36.))
                    .selected(selected_scroll_frame_rate == frame_rate)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsAction::ScrollRate(frame_rate))
                    }))
            })
            .collect::<Vec<_>>();
        let lyric_transition = settings.lyric_transition;
        let transition_controls = h_flex().gap_2().children([
            Button::new("lyric-transition-reveal")
                .label("揭示")
                .ghost()
                .selected(lyric_transition.style == LyricTransitionStyle::Reveal)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SettingsAction::LyricTransition(LyricTransition {
                        style: LyricTransitionStyle::Reveal,
                        ..lyric_transition
                    }))
                })),
            Button::new("lyric-transition-slide")
                .label("滑入")
                .ghost()
                .selected(lyric_transition.style == LyricTransitionStyle::Slide)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SettingsAction::LyricTransition(LyricTransition {
                        style: LyricTransitionStyle::Slide,
                        ..lyric_transition
                    }))
                })),
        ]);
        let curve_controls = h_flex().gap_2().children(
            [
                ("linear", "线性", LyricTransitionCurve::Linear),
                ("quad", "缓出", LyricTransitionCurve::EaseOutQuad),
                ("cubic", "柔和", LyricTransitionCurve::EaseOutCubic),
                ("quart", "顺滑", LyricTransitionCurve::EaseOutQuart),
            ]
            .into_iter()
            .map(|(id, label, curve)| {
                Button::new(format!("lyric-curve-{id}"))
                    .label(label)
                    .ghost()
                    .selected(lyric_transition.curve == curve)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsAction::LyricTransition(LyricTransition {
                            curve,
                            ..lyric_transition
                        }))
                    }))
            }),
        );
        div()
            .relative()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .id("settings-scroll")
                    .size_full()
                    .track_scroll(&self.settings_scroll_handle)
                    .overflow_y_scroll()
                    .child(h_flex().w_full().items_start().justify_center().child(
                        v_flex()
                        .w_full()
                        .max_w(px(760.))
                        .gap_6()
                        .px(page_horizontal_padding(narrow))
                        .pt_8()
                        .pb_8()
                        .child(
                            div()
                                .text_size(if narrow { px(22.) } else { px(24.) })
                                .font_semibold()
                                .child("设置"),
                        )
                        .child(
                            v_flex()
                                .gap_4()
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(div().font_medium().child("主题偏好"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("选择固定的亮色、暗色，或跟随系统外观"),
                                        )
                                        .child(h_flex().w_full().gap_1().children(theme_mode_buttons))
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("搜索来源"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("仅影响后续搜索；已打开的历史搜索页按新设置重新查询"),
                                        )
                                        .child(h_flex().w_full().gap_1().children(search_mode_buttons))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.secondary_foreground)
                                                .child(search_mode_description),
                                        )
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("背景"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("选择一张图片作为毛玻璃背景，图片会自动模糊"),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    Button::new("pick-background")
                                                        .label(if has_background {
                                                            "更换图片"
                                                        } else {
                                                            "选择图片"
                                                        })
                                                        .outline()
                                                        .flex_1()
                                                        .h(px(38.))
                                                        .on_click(cx.listener(|_, _, _, cx| {
                                                            cx.emit(SettingsAction::PickBackground)
                                                        })),
                                                )
                                                .when(has_background, |row| {
                                                    row.child(
                                                        Button::new("clear-background")
                                                            .label("清除")
                                                            .ghost()
                                                            .h(px(38.))
                                                            .on_click(cx.listener(|_, _, _, cx| {
                                                                cx.emit(SettingsAction::ClearBackground)
                                                            })),
                                                    )
                                                }),
                                        )
                                        .when_some(background_name, |this, name| {
                                            this.child(
                                                div()
                                                    .text_xs()
                                                    .truncate()
                                                    .text_color(theme.muted_foreground)
                                                    .child(name),
                                            )
                                        })
                                        .child(number_setting(
                                            "背景模糊",
                                            "背景图片的高斯模糊半径，0 表示不模糊",
                                            &self.settings_inputs.background_blur,
                                            "px",
                                            true,
                                        ))
                                        .child(number_setting(
                                            "面板不透明度",
                                            "玻璃面板的不透明度，越低背景越明显",
                                            &self.settings_inputs.background_opacity,
                                            "%",
                                            true,
                                        )),
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("托盘图标"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("选择系统托盘图标的显示样式"),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .children(tray_icon_buttons),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("窗口装饰"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("SSD 使用系统绘制标题栏；CSD 由 Cadence 绘制窗口按钮和边框。切换后立即生效"),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .children(window_decoration_buttons),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_3()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("字体"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("按优先级填写字体名称，以逗号分隔"),
                                        )
                                        .child(font_field(
                                            "UI 字体",
                                            "应用于整个界面",
                                            &self.settings_inputs.ui_font,
                                        ))
                                        .child(font_field(
                                            "等宽字体",
                                            "应用于时间等定宽文本",
                                            &self.settings_inputs.monospace_font,
                                        ))
                                        .child(font_field(
                                            "歌词字体",
                                            "应用于主歌词、翻译与注音",
                                            &self.settings_inputs.lyric_font,
                                        ))
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .justify_end()
                                                .gap_2()
                                                .child(
                                                    Button::new("reset-font-settings")
                                                        .label("恢复默认")
                                                        .outline()
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.reset_font_inputs(window, cx)
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("apply-font-settings")
                                                        .label("应用字体")
                                                        .primary()
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.apply_font_settings(window, cx)
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("首选播放音质"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("应用于后续加载的歌曲"),
                                        )
                                        .children(quality_rows),
                                )
                                .child(sources)
                                .child(
                                    v_flex()
                                        .gap_4()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("缓存与历史"))
                                        .child(number_setting(
                                            "歌曲缓存上限",
                                            "超过上限时自动清理最久未播放的歌曲",
                                            &self.settings_inputs.audio_cache_limit,
                                            "GB",
                                            false,
                                        ))
                                        .child(number_setting(
                                            "图片内存缓存",
                                            "图片最大缓存数，缩小该数值可以减少内存占用，但同屏显示图片超过该数值会出现渲染问题",
                                            &self.settings_inputs.image_cache_capacity,
                                            "张",
                                            true,
                                        ))
                                        .child(number_setting(
                                            "页面历史上限",
                                            "最多保留的页面数量（包含当前页），缩小该数值会立即清理最早的历史页面",
                                            &self.settings_inputs.navigation_history_limit,
                                            "页",
                                            true,
                                        )),
                                )
                                .child(
                                    v_flex()
                                        .gap_4()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("歌词页样式"))
                                        .child(number_setting(
                                            "歌词字号缩放",
                                            "缩放主歌词、翻译与注音的文字大小，行高随之等比例调整",
                                            &self.settings_inputs.lyric_transition_duration,
                                            "%",
                                            false,
                                        ))
                                        .child(number_setting(
                                            "歌词行间距",
                                            "调整相邻歌词之间的留白",
                                            &self.settings_inputs.lyric_line_spacing,
                                            "%",
                                            true,
                                        ))
                                        .child(number_setting(
                                            "封面背景混色下限",
                                            "为封面背景引入主题色调，封面背景至少会混入该比例的主题背景色",
                                            &self.settings_inputs.lyric_background_min_overlay,
                                            "%",
                                            true,
                                        ))
                                        .child(number_setting(
                                            "封面背景彩度上限",
                                            "封面背景的最高彩度，如果最低混色后彩度高于上限会继续增加混合比例",
                                            &self.settings_inputs.lyric_background_chroma,
                                            "",
                                            true,
                                        ))
                                        .child(number_setting(
                                            "歌词文字对比度下限",
                                            "混色后若歌词文字对比度低于此值则调整背景明度；实际可达值受主题颜色限制",
                                            &self.settings_inputs.lyric_background_contrast,
                                            "∶1",
                                            true,
                                        ))
                                        .child(div().text_xs().text_color(theme.secondary_foreground).child("歌词页开合动画"))
                                        .child(transition_controls)
                                        .child(curve_controls)
                                        .child(number_setting(
                                            "动画时长",
                                            "开合动画时长（1–1000 毫秒）",
                                            &self.settings_inputs.lyric_font_scale,
                                            "ms",
                                            true,
                                        )),
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .pt_4()
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .child(div().font_medium().child("动画帧率"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("默认表示跟随显示器刷新率；越高越流畅，也会增加资源消耗"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.secondary_foreground)
                                                .child("歌词逐字高亮与横向跟随"),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .children(highlight_frame_rate_buttons),
                                        )
                                        .child(
                                            div()
                                                .pt_1()
                                                .text_xs()
                                                .text_color(theme.secondary_foreground)
                                                .child("歌词平滑滚动"),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .children(scroll_frame_rate_buttons),
                                        )
                                        .child(
                                            div()
                                                .pt_1()
                                                .text_xs()
                                                .text_color(theme.secondary_foreground)
                                                .child("播放进度条"),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .children(progress_frame_rate_buttons),
                                        ),
                                ),
                        ),
                    )),
            )
            .vertical_scrollbar(&self.settings_scroll_handle)
            .into_any_element()
    }
}

impl CadenceView {
    pub(super) fn handle_settings_action(
        &mut self,
        action: &SettingsAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            SettingsAction::ThemeMode(mode) => self.set_color_theme_mode(*mode, window, cx),
            SettingsAction::PickBackground => self.pick_background(cx),
            SettingsAction::ClearBackground => self.set_background_image(None, cx),
            SettingsAction::TrayIcon(style) => self.set_tray_icon_style(*style, cx),
            SettingsAction::WindowDecoration(decoration) => {
                self.set_window_decoration(*decoration, window, cx)
            }
            SettingsAction::Quality(quality) => self.set_preferred_playback_quality(*quality, cx),
            SettingsAction::SearchMode(mode) => {
                if self.preferences.read(cx).settings.search_mode != *mode {
                    self.preferences.update(cx, |preferences, cx| {
                        preferences.settings.search_mode = *mode;
                        preferences.save();
                        cx.notify();
                    });
                    self.browser.update(cx, |browser, cx| {
                        browser.refresh_search_context(cx);
                    });
                    cx.notify();
                }
            }
            SettingsAction::ImportSourceFile => {
                let selection = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("选择 LX 音源脚本".into()),
                });
                cx.spawn(async move |this, cx| {
                    let result = async {
                        let Some(path) =
                            selection.await??.and_then(|paths| paths.into_iter().next())
                        else {
                            return Ok(None);
                        };
                        RUNTIME
                            .spawn(async move { SourceScript::from_file(&path).await })
                            .await?
                            .map(Some)
                    }
                    .await;
                    let _ = this.update(cx, |this, cx| this.finish_source_import(result, cx));
                })
                .detach();
            }
            SettingsAction::ImportSourceUrl(url) => {
                let url = url.clone();
                let task = RUNTIME.spawn(async move { SourceScript::from_url(&url).await });
                cx.spawn(async move |this, cx| {
                    let result = task
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|result| result.map(Some));
                    let _ = this.update(cx, |this, cx| this.finish_source_import(result, cx));
                })
                .detach();
            }
            SettingsAction::SelectSource(id) => {
                let selected = self
                    .preferences
                    .read(cx)
                    .settings
                    .source_scripts
                    .iter()
                    .find(|source| source.stable_key() == *id)
                    .map(|source| {
                        (
                            source.stable_key(),
                            source.code.clone(),
                            source.metadata.is_none(),
                        )
                    });
                if let Some((source_id, code, needs_inspect)) = selected {
                    self.settings_page.update(cx, |page, page_cx| {
                        page.show_source_detail(source_id.clone(), needs_inspect, page_cx);
                    });
                    if needs_inspect {
                        self.inspect_legacy_source(source_id, code, cx);
                    }
                } else {
                    self.settings_page.update(cx, |page, page_cx| {
                        page.close_source_detail_if(id, page_cx);
                    });
                }
            }
            SettingsAction::CloseSourceDetail => {
                self.settings_page.update(cx, |page, page_cx| {
                    let selected = page.selected_source_id.clone().unwrap_or_default();
                    page.close_source_detail_if(&selected, page_cx);
                });
            }
            SettingsAction::ToggleSource(id) => {
                self.preferences.update(cx, |preferences, cx| {
                    if let Some(source) = preferences
                        .settings
                        .source_scripts
                        .iter_mut()
                        .find(|source| source.stable_key() == *id)
                    {
                        source.enabled = !source.enabled;
                        preferences.save();
                        cx.notify();
                    }
                });
            }
            SettingsAction::DeleteSource(id) => {
                let mut removed = false;
                self.preferences.update(cx, |preferences, cx| {
                    let sources = &mut preferences.settings.source_scripts;
                    let before = sources.len();
                    sources.retain(|source| source.stable_key() != *id);
                    removed = sources.len() != before;
                    if removed {
                        preferences.save();
                        cx.notify();
                    }
                });
                if removed {
                    self.settings_page.update(cx, |page, page_cx| {
                        page.close_source_detail_if(id, page_cx);
                    });
                }
            }
            SettingsAction::ProgressRate(rate) => self.set_progress_frame_rate(*rate, window, cx),
            SettingsAction::HighlightRate(rate) => {
                self.set_lyric_highlight_frame_rate(*rate, window, cx)
            }
            SettingsAction::ScrollRate(rate) => self.set_lyric_scroll_frame_rate(*rate, window, cx),
            SettingsAction::LyricTransition(animation) => {
                let animation = *animation;
                self.preferences.update(cx, |preferences, cx| {
                    preferences.settings.lyric_transition = animation;
                    cx.notify();
                });
                self.preferences.read(cx).save();
                cx.notify();
            }
            SettingsAction::AudioCacheLimit(value) => self.set_audio_cache_limit(*value, cx),
            SettingsAction::ImageCacheCapacity(value) => self.set_image_cache_capacity(*value, cx),
            SettingsAction::HistoryLimit(value) => self.set_navigation_history_limit(*value, cx),
            SettingsAction::Scale { lyric, spacing } => {
                self.set_scale_settings(*lyric, *spacing, cx)
            }
            SettingsAction::Background { blur, opacity } => {
                self.set_background_settings(*blur, *opacity, window, cx)
            }
            SettingsAction::LyricBackground {
                min_overlay_percent,
                chroma,
                contrast,
            } => {
                let settings = &self.preferences.read(cx).settings;
                if settings.lyric_background_min_overlay_percent == *min_overlay_percent
                    && settings.lyric_background_chroma == *chroma
                    && settings.lyric_background_contrast == *contrast
                {
                    return;
                }
                self.preferences.update(cx, |preferences, cx| {
                    preferences.settings.lyric_background_min_overlay_percent =
                        *min_overlay_percent;
                    preferences.settings.lyric_background_chroma = *chroma;
                    preferences.settings.lyric_background_contrast = *contrast;
                    cx.notify();
                });
                self.preferences.read(cx).save();
            }
            SettingsAction::Fonts {
                ui,
                monospace,
                lyrics,
            } => self.set_font_settings(ui.clone(), monospace.clone(), lyrics.clone(), window, cx),
        }
    }

    fn inspect_legacy_source(&mut self, id: String, code: Arc<str>, cx: &mut Context<Self>) {
        let code_snapshot = code.to_string();
        let task_code = code_snapshot.clone();
        let task = RUNTIME.spawn(async move {
            tokio::task::spawn_blocking(move || SourceScript::inspect_metadata(&task_code))
                .await
                .context("脚本声明检查任务异常退出")?
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let error = result.as_ref().err().map(|error| format!("{error:#}"));
                if let Ok(metadata) = &result {
                    let metadata = metadata.clone();
                    let identity = id.clone();
                    let code_snapshot = code_snapshot.clone();
                    this.preferences.update(cx, |preferences, cx| {
                        if let Some(source) =
                            preferences
                                .settings
                                .source_scripts
                                .iter_mut()
                                .find(|source| {
                                    source.stable_key() == identity
                                        && source.code.as_ref() == code_snapshot.as_str()
                                })
                            && source.metadata.is_none()
                        {
                            source.metadata = Some(metadata);
                            preferences.save();
                            cx.notify();
                        }
                    });
                }
                this.settings_page.update(cx, |page, cx| {
                    page.finish_source_detail_inspect(&id, error, cx);
                });
            });
        })
        .detach();
    }

    fn finish_source_import(
        &mut self,
        result: anyhow::Result<Option<SourceScript>>,
        cx: &mut Context<Self>,
    ) {
        let result = result.and_then(|source| {
            if let Some(source) = source {
                self.preferences.update(cx, |preferences, cx| {
                    source.add_to(&mut preferences.settings.source_scripts)?;
                    preferences.save();
                    cx.notify();
                    Ok::<(), anyhow::Error>(())
                })?;
            }
            Ok(())
        });
        if let Err(error) = result {
            self.notify_error(format!("导入音源脚本失败：{error:#}"), cx);
        }
    }

    fn pick_background(&mut self, cx: &mut Context<Self>) {
        let task = RUNTIME.spawn(async {
            let files = SelectedFiles::open_file()
                .title("选择背景图片")
                .modal(true)
                .filter(
                    FileFilter::new("图片")
                        .mimetype("image/png")
                        .mimetype("image/jpeg")
                        .mimetype("image/webp"),
                )
                .send()
                .await?
                .response()?;
            let uri = files.uris().first().context("未选择文件")?;
            let url = url::Url::parse(uri.as_str()).context("无效的文件地址")?;
            url.to_file_path()
                .map_err(|_| anyhow::anyhow!("不是本地文件"))
        });
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            let _ = this.update(cx, |this, cx| match result {
                Ok(path) => {
                    this.set_background_image(Some(path.to_string_lossy().into_owned()), cx)
                }
                Err(error) => this.notify_error(format!("选择背景图片失败：{error:#}"), cx),
            });
        })
        .detach();
    }

    fn set_background_image(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        let changed = self.preferences.update(cx, |preferences, cx| {
            if preferences.settings.background_image == path {
                return false;
            }
            preferences.settings.background_image = path;
            cx.notify();
            true
        });
        if !changed {
            return;
        }
        self.preferences
            .update(cx, |preferences, cx| preferences.apply_theme(None, cx));
        self.reload_background_image(cx);
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_color_theme_mode(
        &mut self,
        mode: ColorThemeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preferences.read(cx).settings.color_theme_mode == mode {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.color_theme_mode = mode;
            cx.notify();
        });
        self.preferences.update(cx, |preferences, cx| {
            preferences.apply_theme(Some(window), cx)
        });
        self.preferences.read(cx).save();
    }

    fn set_tray_icon_style(&mut self, style: TrayIconStyle, cx: &mut Context<Self>) {
        if self.preferences.read(cx).settings.tray_icon_style == style {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.tray_icon_style = style;
            cx.notify();
        });
        crate::set_tray_icon_style(style.resolve(cx.window_appearance()), cx);
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_background_settings(
        &mut self,
        blur: u32,
        opacity: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (current_blur, current_opacity) = {
            let settings = &self.preferences.read(cx).settings;
            (settings.background_blur, settings.background_opacity)
        };
        if blur == current_blur && opacity == current_opacity {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.background_blur = blur;
            preferences.settings.background_opacity = opacity;
            cx.notify();
        });
        if opacity != current_opacity {
            self.preferences.update(cx, |preferences, cx| {
                preferences.apply_theme(Some(window), cx)
            });
        }
        if blur != current_blur {
            self.reload_background_image(cx);
        }
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_window_decoration(
        &mut self,
        decoration: WindowDecoration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preferences.read(cx).settings.window_decoration == decoration {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.window_decoration = decoration;
            cx.notify();
        });
        window.request_decorations(match decoration {
            WindowDecoration::Ssd => WindowDecorations::Server,
            WindowDecoration::Csd => WindowDecorations::Client,
        });
        self.preferences.read(cx).save();
        window.set_background_appearance(match window.window_decorations() {
            Decorations::Client { .. } => WindowBackgroundAppearance::Transparent,
            Decorations::Server => WindowBackgroundAppearance::Opaque,
        });
        window.refresh();
        cx.notify();
    }

    fn set_preferred_playback_quality(&mut self, quality: Quality, cx: &mut Context<Self>) {
        if self.preferences.read(cx).settings.playback_quality == quality {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.playback_quality = quality;
            cx.notify();
        });
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_audio_cache_limit(&mut self, value: u64, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.audio_cache_limit_gb;
        if value == current {
            return;
        }

        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.audio_cache_limit_gb = value;
            cx.notify();
        });
        if let Some(cache) = &self.playback.read(cx).audio_cache {
            cache.set_max_size_bytes(audio_cache_limit_bytes(value));
        }
        self.preferences.read(cx).save();
        self.playback
            .update(cx, |playback, _| playback.start_audio_cache_maintenance());
        cx.notify();
    }

    fn set_image_cache_capacity(&mut self, value: usize, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.image_cache_capacity;
        if value == current {
            return;
        }

        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.image_cache_capacity = value;
            cx.notify();
        });
        self.image_cache
            .update(cx, |cache, _| cache.set_capacity(value));
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_navigation_history_limit(&mut self, value: usize, cx: &mut Context<Self>) {
        let current = self.preferences.read(cx).settings.navigation_history_limit;
        if value == current {
            return;
        }

        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.navigation_history_limit = value;
            cx.notify();
        });
        self.browser.update(cx, |browser, cx| {
            browser.navigation_history.set_limit(value);
            browser.page_resource_cache.prune();
            cx.notify();
        });
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_scale_settings(&mut self, lyric: u32, spacing: u32, cx: &mut Context<Self>) {
        if lyric == self.preferences.read(cx).settings.lyric_font_scale
            && spacing == self.preferences.read(cx).settings.lyric_line_spacing
        {
            return;
        }

        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.lyric_font_scale = lyric;
            cx.notify();
        });
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.lyric_line_spacing = spacing;
            cx.notify();
        });
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_font_settings(
        &mut self,
        ui: Vec<String>,
        monospace: Vec<String>,
        lyrics: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.ui_font_families = ui;
            preferences.settings.monospace_font_families = monospace;
            preferences.settings.lyric_font_families = lyrics;
            preferences.fonts = design::resolve_fonts(
                &preferences.settings.ui_font_families,
                &preferences.settings.monospace_font_families,
                &preferences.settings.lyric_font_families,
                cx,
            );
            cx.notify();
        });
        self.preferences.update(cx, |preferences, cx| {
            preferences.apply_theme(Some(window), cx)
        });
        self.lyrics_view
            .update(cx, |view, cx| view.reset_layout(cx));
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_progress_frame_rate(
        &mut self,
        frame_rate: FrameRate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preferences.read(cx).settings.progress_frame_rate == frame_rate {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.progress_frame_rate = frame_rate;
            cx.notify();
        });
        window.set_inactive_frame_interval(self.inactive_window_frame_interval(cx));
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_lyric_highlight_frame_rate(
        &mut self,
        frame_rate: FrameRate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .preferences
            .read(cx)
            .settings
            .lyric_highlight_frame_rate
            == frame_rate
        {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.lyric_highlight_frame_rate = frame_rate;
            cx.notify();
        });
        self.lyrics_view
            .update(cx, |view, _| view.reset_lyric_animation_frames());
        window.set_inactive_frame_interval(self.inactive_window_frame_interval(cx));
        self.preferences.read(cx).save();
        cx.notify();
    }

    fn set_lyric_scroll_frame_rate(
        &mut self,
        frame_rate: FrameRate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preferences.read(cx).settings.lyric_scroll_frame_rate == frame_rate {
            return;
        }
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.lyric_scroll_frame_rate = frame_rate;
            cx.notify();
        });
        self.lyrics_view
            .update(cx, |view, _| view.reset_lyric_animation_frames());
        window.set_inactive_frame_interval(self.inactive_window_frame_interval(cx));
        self.preferences.read(cx).save();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::{
        AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, StyleRefinement,
        Styled as _, TestAppContext, Window, div, font, px,
    };
    use gpui_component::{input::InputEvent, v_flex};

    use super::{Preferences, SettingsAction, SettingsPage};
    use crate::design::{AppFonts, ColorTheme};
    use crate::settings::AppSettings;

    struct TestSettingsPage {
        page: Entity<SettingsPage>,
    }

    impl Render for TestSettingsPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .size_full()
                .child(div().h(px(72.)).flex_shrink_0())
                .child(
                    self.page
                        .clone()
                        .cached(StyleRefinement::default().flex_1().w_full().min_h_0()),
                )
                .child(div().h(px(112.)).flex_shrink_0())
        }
    }

    #[gpui::test]
    fn test_number_settings_commit_on_step(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let preferences = cx.new(|_| Preferences {
            settings: AppSettings::default(),
            fonts: AppFonts {
                ui: font(".SystemUIFont"),
                monospace: font(".SystemUIFont"),
                lyrics: font(".SystemUIFont"),
            },
            color_theme: ColorTheme::default(),
            writer: None,
        });
        let (page, cx) = cx.add_window_view(|window, cx| {
            let mut page = SettingsPage::new(preferences, window, cx);
            page.attach_window(window, cx);
            page
        });
        cx.simulate_resize(gpui::size(px(1080.), px(2400.)));
        let actions = Rc::new(std::cell::RefCell::new(Vec::new()));
        let received = actions.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&page, move |_, event: &SettingsAction, _| {
                let value = match event {
                    SettingsAction::AudioCacheLimit(value) => *value,
                    SettingsAction::ImageCacheCapacity(value)
                    | SettingsAction::HistoryLimit(value) => *value as u64,
                    SettingsAction::LyricTransition(animation) => u64::from(animation.duration_ms),
                    SettingsAction::Scale { lyric, spacing } => u64::from((*lyric).max(*spacing)),
                    _ => return,
                };
                received.borrow_mut().push(value);
            })
        });
        let inputs = page.read_with(cx, |page, _| {
            vec![
                (page.settings_inputs.audio_cache_limit.clone(), 1),
                (page.settings_inputs.image_cache_capacity.clone(), 1),
                (page.settings_inputs.navigation_history_limit.clone(), 1),
                (page.settings_inputs.lyric_font_scale.clone(), 10),
                (page.settings_inputs.lyric_line_spacing.clone(), 10),
            ]
        });
        for (input, step) in inputs {
            let initial = if step == 10 { 100 } else { 90 };
            cx.update(|window, cx| {
                input.update(cx, |input, cx| {
                    input.set_value(initial.to_string(), window, cx)
                })
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            actions.borrow_mut().clear();
            let bounds = input.read_with(cx, |input, _| input.input_bounds());
            let increment = gpui::point(bounds.origin.x + px(92.), bounds.center().y);
            cx.simulate_click(increment, gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(
                input.read_with(cx, |input, _| input.value().to_string()),
                (initial + step).to_string()
            );
            assert_eq!(*actions.borrow(), vec![initial + step]);
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.simulate_click(
                gpui::point(bounds.origin.x - px(16.), bounds.center().y),
                gpui::Modifiers::none(),
            );
            cx.run_until_parked();
            assert_eq!(*actions.borrow(), vec![initial + step, initial]);
        }
        actions.borrow_mut().clear();
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("150");
        assert!(actions.borrow().is_empty());
        cx.simulate_keystrokes("enter");
        assert_eq!(*actions.borrow(), vec![150]);
    }

    #[gpui::test]
    fn test_lyric_background_settings(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let preferences = cx.new(|_| Preferences {
            settings: AppSettings::default(),
            fonts: AppFonts {
                ui: font(".SystemUIFont"),
                monospace: font(".SystemUIFont"),
                lyrics: font(".SystemUIFont"),
            },
            color_theme: ColorTheme::default(),
            writer: None,
        });
        let (page, cx) = cx.add_window_view(|window, cx| {
            let mut page = SettingsPage::new(preferences, window, cx);
            page.attach_window(window, cx);
            page
        });
        cx.simulate_resize(gpui::size(px(1080.), px(3000.)));
        cx.update(|window, _| window.activate_window());
        let actions = Rc::new(std::cell::RefCell::new(Vec::new()));
        let received = actions.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&page, move |_, event: &SettingsAction, _| {
                if let SettingsAction::LyricBackground {
                    min_overlay_percent,
                    chroma,
                    contrast,
                } = event
                {
                    received
                        .borrow_mut()
                        .push((*min_overlay_percent, *chroma, *contrast));
                }
            })
        });
        let inputs = page.read_with(cx, |page, _| {
            [
                (
                    page.settings_inputs.lyric_background_min_overlay.clone(),
                    (45, 0.12, 4.),
                ),
                (
                    page.settings_inputs.lyric_background_chroma.clone(),
                    (45, 0.13, 4.),
                ),
                (
                    page.settings_inputs.lyric_background_contrast.clone(),
                    (45, 0.13, 4.1),
                ),
            ]
        });
        for (input, expected) in inputs {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let bounds = input.read_with(cx, |input, _| input.input_bounds());
            cx.simulate_click(
                gpui::point(bounds.origin.x + px(92.), bounds.center().y),
                gpui::Modifiers::none(),
            );
            cx.run_until_parked();
            assert_eq!(actions.borrow().last(), Some(&expected));
        }
        actions.borrow_mut().clear();
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("3.2");
        assert!(actions.borrow().is_empty());
        cx.simulate_keystrokes("enter");
        assert_eq!(actions.borrow().last(), Some(&(45, 0.13, 3.2)));
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("6.5");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let min_overlay = page.read_with(cx, |page, cx| {
            assert_eq!(
                page.settings_inputs
                    .lyric_background_contrast
                    .read(cx)
                    .value(),
                "6.5"
            );
            page.settings_inputs.lyric_background_min_overlay.clone()
        });
        cx.update(|window, cx| min_overlay.update(cx, |input, cx| input.focus(window, cx)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert_eq!(actions.borrow().last(), Some(&(45, 0.13, 6.5)));
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("0");
        cx.simulate_keystrokes("enter");
        assert_eq!(actions.borrow().last(), Some(&(0, 0.13, 6.5)));
    }

    #[gpui::test]
    fn test_settings_cache_and_window_binding(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let preferences = cx.new(|_| Preferences {
            settings: AppSettings::default(),
            fonts: AppFonts {
                ui: font(".SystemUIFont"),
                monospace: font(".SystemUIFont"),
                lyrics: font(".SystemUIFont"),
            },
            color_theme: ColorTheme::default(),
            writer: None,
        });
        let (host, cx) = cx.add_window_view(|window, cx| TestSettingsPage {
            page: cx.new(|cx| SettingsPage::new(preferences.clone(), window, cx)),
        });
        let page = host.read_with(cx, |host, _| host.page.clone());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let before = page.read_with(cx, |page, _| page.render_count);
        let expected_height = cx.update(|window, _| window.viewport_size().height - px(184.));
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.settings_scroll_handle.bounds().size.height,
                expected_height
            )
        });
        for _ in 0..3 {
            host.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        assert_eq!(page.read_with(cx, |page, _| page.render_count), before);
        preferences.update(cx, |preferences, cx| {
            preferences.settings.progress_frame_rate = crate::settings::FrameRate::Fps90;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(page.read_with(cx, |page, _| page.render_count) > before);

        page.update(cx, |page, cx| {
            page.settings_scroll_handle
                .set_offset(gpui::point(px(0.), px(-650.)));
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let scrolled = page.read_with(cx, |page, _| page.render_count);
        for _ in 0..3 {
            host.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        assert_eq!(page.read_with(cx, |page, _| page.render_count), scrolled);

        let events = Rc::new(Cell::new(0));
        let received = events.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&page, move |_, event: &SettingsAction, _| {
                if matches!(event, SettingsAction::AudioCacheLimit(12)) {
                    received.set(received.get() + 1);
                }
            })
        });
        cx.update(|window, cx| {
            page.update(cx, |page, cx| {
                page.attach_window(window, cx);
                page.attach_window(window, cx);
                page.settings_inputs
                    .audio_cache_limit
                    .update(cx, |input, cx| {
                        input.set_value("12", window, cx);
                        cx.emit(InputEvent::Blur);
                    });
            })
        });
        cx.run_until_parked();
        assert_eq!(events.get(), 1);
        // 页面只发出提交意图，草稿输入不会自行覆盖共享配置。
        assert_ne!(
            preferences.read_with(cx, |preferences, _| preferences
                .settings
                .audio_cache_limit_gb),
            12
        );
    }
}
