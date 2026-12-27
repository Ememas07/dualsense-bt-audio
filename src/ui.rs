//! Clean dark-themed `eframe` UI for DualSense BT Audio.

use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};

use crate::capture::{AudioDeviceInfo, list_render_devices};
use crate::config::AppConfig;
use crate::engine::{EngineHandle, Telemetry};

const ACCENT_BLUE: Color32 = Color32::from_rgb(0, 118, 224);
const ACCENT_GREEN: Color32 = Color32::from_rgb(46, 204, 113);
const ACCENT_AMBER: Color32 = Color32::from_rgb(241, 196, 15);
const ACCENT_RED: Color32 = Color32::from_rgb(231, 76, 60);
const CARD_BG: Color32 = Color32::from_rgb(28, 31, 38);
const CARD_BORDER: Color32 = Color32::from_rgb(48, 53, 66);

pub struct DualSenseApp {
    config: AppConfig,
    devices: Vec<AudioDeviceInfo>,
    engine: EngineHandle,
}

impl DualSenseApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_theme(&cc.egui_ctx);
        let config = AppConfig::load();
        let devices = list_render_devices();
        let engine = EngineHandle::start(config.clone());
        Self {
            config,
            devices,
            engine,
        }
    }

    fn refresh_devices(&mut self) {
        self.devices = list_render_devices();
    }

    fn save_if_changed(&self, before: &AppConfig) {
        if &self.config != before {
            self.config.save();
            self.engine.update_config(self.config.clone());
        }
    }
}

impl eframe::App for DualSenseApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let tel = self.engine.telemetry();
        let before = self.config.clone();

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(16.0))
            .show(ctx, |ui| {
                self.draw_header(ui, &tel);
                ui.add_space(12.0);
                self.draw_audio_source(ui, &tel);
                ui.add_space(10.0);
                self.draw_speaker_card(ui, &tel);
                ui.add_space(10.0);
                self.draw_haptics_card(ui, &tel);
                ui.add_space(12.0);
                self.draw_footer(ui, &tel);
            });

        self.save_if_changed(&before);

        let interval = if tel.streaming || tel.active_mode != "Idle" {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(250)
        };
        ctx.request_repaint_after(interval);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.config.save();
    }
}

impl DualSenseApp {
    fn draw_header(&self, ui: &mut egui::Ui, tel: &Telemetry) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("DualSense BT Audio")
                        .size(22.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.label(
                    RichText::new("Clone Windows audio to speaker & HD haptics (USB or Bluetooth)")
                        .size(12.0)
                        .color(Color32::from_gray(165)),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (dot_color, badge_text) = if tel.controller.connected {
                    let charge = if tel.controller.charging { " ⚡" } else { "" };
                    (
                        ACCENT_GREEN,
                        format!("{}  {}%{charge}", tel.controller.model_name, tel.controller.battery_percent),
                    )
                } else {
                    (ACCENT_AMBER, "No DualSense".into())
                };
                egui::Frame::new()
                    .fill(CARD_BG)
                    .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                            ui.painter()
                                .circle_filled(rect.center(), 4.0, dot_color);
                            ui.label(RichText::new(badge_text).size(12.0).color(Color32::WHITE));
                        });
                    });
            });
        });

        if tel.controller.connected && tel.controller.headphones_plugged {
            ui.add_space(6.0);
            ui.label(
                RichText::new("🎧 3.5 mm headphones detected on controller")
                    .size(11.5)
                    .color(ACCENT_AMBER),
            );
        }
    }

    fn draw_audio_source(&mut self, ui: &mut egui::Ui, tel: &Telemetry) {
        card(ui, "Audio Source", |ui| {
            let selected_label = match &self.config.device_id {
                None => "Default Output Device".to_string(),
                Some(id) => self
                    .devices
                    .iter()
                    .find(|d| &d.id == id)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "Disconnected Device".to_string()),
            };

            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("audio_device_select")
                    .width((ui.available_width() - 78.0).max(160.0))
                    .selected_text(selected_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                self.config.device_id.is_none(),
                                "Default Output Device",
                            )
                            .clicked()
                        {
                            self.config.device_id = None;
                        }
                        ui.separator();
                        for dev in &self.devices {
                            let label = if dev.is_default {
                                format!("{} (Default)", dev.name)
                            } else {
                                dev.name.clone()
                            };
                            if ui
                                .selectable_label(
                                    self.config.device_id.as_deref() == Some(dev.id.as_str()),
                                    label,
                                )
                                .clicked()
                            {
                                self.config.device_id = Some(dev.id.clone());
                            }
                        }
                    });
                if ui.button("Refresh").clicked() {
                    self.refresh_devices();
                }
            });

            if tel.streaming && tel.capture_rate > 0 {
                ui.add_space(4.0);
                let out_desc = if tel.controller.connected && !tel.controller.is_bluetooth {
                    let out_khz = if tel.output_rate > 0 {
                        tel.output_rate as f32 / 1000.0
                    } else {
                        48.0
                    };
                    format!("USB 4ch: {out_khz:.1} kHz PCM (uncompressed speaker + haptics)")
                } else {
                    "BT Speaker: 45.0 kHz Opus CELT (160 kbps)".to_string()
                };
                ui.label(
                    RichText::new(format!(
                        "Input: {:.1} kHz · {} ch  →  {out_desc}",
                        tel.capture_rate as f32 / 1000.0,
                        tel.capture_channels
                    ))
                    .size(11.0)
                    .color(Color32::from_gray(150)),
                );
            }
        });
    }

    fn draw_speaker_card(&mut self, ui: &mut egui::Ui, tel: &Telemetry) {
        card(ui, "Controller Speaker", |ui| {
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.config.speaker_enabled, "Enable Speaker");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            tel.controller.connected,
                            egui::Button::new("Test Tone (440 Hz)"),
                        )
                        .clicked()
                    {
                        self.engine.trigger_test_tone();
                    }
                });
            });

            ui.add_enabled_ui(self.config.speaker_enabled, |ui| {
                ui.add_space(4.0);
                let mut vol_pct = (self.config.speaker_volume * 100.0).round();
                ui.horizontal(|ui| {
                    ui.label("Volume");
                    if ui
                        .add(
                            egui::Slider::new(&mut vol_pct, 0.0..=1000.0)
                                .logarithmic(true)
                                .suffix("%")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        self.config.speaker_volume = vol_pct / 100.0;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Hardware Vol");
                    ui.add(egui::Slider::new(&mut self.config.hw_speaker_volume, 0..=255));
                    ui.add_space(8.0);
                    ui.label("Preamp");
                    ui.add(egui::Slider::new(&mut self.config.speaker_preamp, 0..=7));
                });

                ui.add_space(2.0);
                ui.checkbox(
                    &mut self.config.speaker_highpass,
                    "Cut sub-bass below 200 Hz (cleaner on tiny speaker)",
                );
                ui.checkbox(
                    &mut self.config.mute_on_controller_jack,
                    "Auto-mute speaker when 3.5 mm jack is plugged in",
                );
            });

            ui.add_space(6.0);
            vu_meter(ui, "Speaker", tel.speaker_peak, ACCENT_BLUE);
        });
    }

    fn draw_haptics_card(&mut self, ui: &mut egui::Ui, tel: &Telemetry) {
        card(ui, "HD Haptics (Audio-to-Haptics)", |ui| {
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.config.haptics_enabled, "Enable Haptics");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(tel.controller.connected, egui::Button::new("Test Pulse"))
                        .clicked()
                    {
                        self.engine.trigger_test_haptic();
                    }
                });
            });

            ui.add_enabled_ui(self.config.haptics_enabled, |ui| {
                ui.add_space(4.0);
                let mut inten_pct = (self.config.haptics_intensity * 100.0).round();
                ui.horizontal(|ui| {
                    ui.label("Intensity");
                    if ui
                        .add(
                            egui::Slider::new(&mut inten_pct, 0.0..=1000.0)
                                .logarithmic(true)
                                .suffix("%")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        self.config.haptics_intensity = inten_pct / 100.0;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Bass Cutoff");
                    ui.add(
                        egui::Slider::new(&mut self.config.haptics_cutoff_hz, 60.0..=1000.0)
                            .suffix(" Hz")
                            .fixed_decimals(0),
                    );
                });
            });

            ui.add_space(6.0);
            vu_meter(ui, "Actuator L", tel.haptic_peak_l, ACCENT_GREEN);
            ui.add_space(3.0);
            vu_meter(ui, "Actuator R", tel.haptic_peak_r, ACCENT_GREEN);
        });
    }

    fn draw_footer(&mut self, ui: &mut egui::Ui, tel: &Telemetry) {
        let streaming = self.engine.is_streaming();
        ui.horizontal(|ui| {
            let btn = egui::Button::new(
                RichText::new(if streaming {
                    "■  Stop Streaming"
                } else {
                    "▶  Start Streaming"
                })
                .size(14.5)
                .strong()
                .color(Color32::WHITE),
            )
            .fill(if streaming { ACCENT_RED } else { ACCENT_BLUE })
            .min_size(Vec2::new(180.0, 38.0))
            .corner_radius(CornerRadius::same(8));

            if ui.add(btn).clicked() {
                self.engine.set_streaming(!streaming);
            }

            ui.add_space(12.0);
            ui.checkbox(&mut self.config.auto_start, "Auto-start on launch");
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&tel.status_message)
                    .size(11.5)
                    .color(Color32::from_gray(175)),
            );
        });
        ui.label(
            RichText::new(format!(
                "Report: {}  ·  {:.1} pkt/s  ·  {:.2} ms avg ({:.2} ms max)  ·  {} failed",
                tel.active_mode,
                tel.packets_per_sec,
                tel.avg_interval_ms,
                tel.max_interval_ms,
                tel.write_failures,
            ))
            .size(11.0)
            .color(Color32::from_gray(125)),
        );
    }
}

fn card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .size(13.0)
                    .strong()
                    .color(Color32::from_gray(225)),
            );
            ui.add_space(6.0);
            body(ui);
        });
}

fn vu_meter(ui: &mut egui::Ui, label: &str, level: f32, color: Color32) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [68.0, 14.0],
            egui::Label::new(RichText::new(label).size(11.0).color(Color32::from_gray(165))),
        );
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 10.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(18, 20, 26));
        let clamped = level.clamp(0.0, 1.0);
        if clamped > 0.002 {
            let mut fill = rect;
            fill.set_width(rect.width() * clamped);
            let bar_color = if clamped > 0.92 { ACCENT_RED } else { color };
            ui.painter()
                .rect_filled(fill, CornerRadius::same(4), bar_color);
        }
    });
}

fn configure_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(19, 21, 27);
    visuals.panel_fill = Color32::from_rgb(19, 21, 27);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.selection.bg_fill = ACCENT_BLUE;
    ctx.set_visuals(visuals);
}
