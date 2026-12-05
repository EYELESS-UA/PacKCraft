//! Progress window of a running task and the overwrite confirmation.

use egui::{Align, Button, Id, Layout, Modal, ProgressBar, RichText};

use super::format;
use crate::worker::{OverwriteAnswer, Question, TaskHandle};

fn ellipsize(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_owned();
    }
    let tail: String = s.chars().skip(count - (max - 1)).collect();
    format!("…{tail}")
}

/// Draw the progress window. Returns `true` if the user pressed "Cancel".
pub fn window(ctx: &egui::Context, task: &mut TaskHandle) {
    let snap = task.progress.snapshot();
    let pct = snap.fraction().map(|f| (f * 100.0) as u32);
    let title = match pct {
        Some(p) => format!("{p}% — {}", task.title),
        None => task.title.clone(),
    };
    egui::Window::new(title)
        .id(Id::unique(("task", task.id)))
        .collapsible(false)
        .resizable(false)
        .default_width(480.0)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(ctx.content_rect().center())
        .show(ctx, |ui| {
            ui.set_width(480.0);
            ui.horizontal(|ui| {
                if !snap.paused {
                    ui.spinner();
                }
                ui.label(RichText::new(if snap.paused { tr!("Призупинено", "Paused") } else { snap.phase.as_str() }).strong());
            });
            ui.label(ellipsize(&snap.current, 70));
            ui.add_space(4.0);

            egui::Grid::new(("task-grid", task.id))
                .num_columns(4)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    ui.label(tr!("Пройшло часу:", "Elapsed time:"));
                    ui.monospace(format::duration(snap.elapsed));
                    ui.label(tr!("Загальний розмір:", "Total size:"));
                    ui.monospace(if snap.total > 0 { format::bytes_human(snap.total) } else { "—".into() });
                    ui.end_row();

                    ui.label(tr!("Залишилось:", "Remaining:"));
                    ui.monospace(snap.remaining().map(format::duration).unwrap_or_else(|| "—".into()));
                    ui.label(tr!("Оброблено:", "Processed:"));
                    ui.monospace(format::bytes_human(snap.done));
                    ui.end_row();

                    ui.label(tr!("Швидкість:", "Speed:"));
                    ui.monospace(format::speed(snap.speed()));
                    if task.kind.shows_ratio() {
                        ui.label(tr!("Стиснуто / ступінь:", "Packed / ratio:"));
                        ui.monospace(format!(
                            "{} / {}",
                            format::bytes_human(snap.packed),
                            format::ratio(snap.packed, snap.done)
                        ));
                    } else {
                        ui.label(tr!("Файлів:", "Files:"));
                        ui.monospace(format!("{} / {}", snap.files_done, snap.files_total));
                    }
                    ui.end_row();
                });
            ui.add_space(6.0);
            ui.label(tr!("Загальний прогрес:", "Total progress:"));
            match snap.fraction() {
                Some(f) => ui.add(ProgressBar::new(f).show_percentage()),
                None => ui.add(ProgressBar::new(0.0).animate(true)),
            };
            ui.label(tr!("Поточний файл:", "Current file:"));
            ui.add(ProgressBar::new(snap.file_fraction().unwrap_or(0.0)));
            ui.add_space(6.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(Button::new(tr!("✖ Скасувати", "✖ Cancel")).min_size([100.0, 26.0].into())).clicked() {
                    task.progress.cancel();
                }
                if ui.add(Button::new(tr!("⏬ Фоновий режим", "⏬ Background")).min_size([120.0, 26.0].into())).clicked() {
                    task.background = true;
                }
                let label = if snap.paused { tr!("▶ Продовжити", "▶ Resume") } else { tr!("⏸ Пауза", "⏸ Pause") };
                if ui.add(Button::new(label).min_size([110.0, 26.0].into())).clicked() {
                    task.progress.set_paused(!snap.paused);
                }
            });
        });
}

/// Show a pending question of a task. Returns the answer once given.
pub fn question(ctx: &egui::Context, task_id: u64, q: &Question) -> Option<OverwriteAnswer> {
    let mut answer = None;
    Modal::new(Id::unique(("question", task_id))).show(ctx, |ui| {
        ui.set_width(480.0);
        match q {
            Question::Overwrite {
                path,
                existing_size,
                existing_modified,
                new_size,
                new_modified,
            } => {
                ui.heading(tr!("Підтвердження заміни файлу", "Confirm File Replace"));
                ui.add_space(4.0);
                ui.label(tr!("Файл уже існує:", "The file already exists:"));
                ui.label(RichText::new(path.display().to_string()).strong());
                ui.add_space(4.0);
                egui::Grid::new("ow").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.label(tr!("Існуючий:", "Existing:"));
                    ui.label(format!(
                        "{}  {}",
                        existing_size.map(format::bytes_human).unwrap_or_default(),
                        format::time(*existing_modified)
                    ));
                    ui.end_row();
                    ui.label(tr!("Новий:", "New:"));
                    ui.label(format!("{}  {}", format::bytes_human(*new_size), format::time(*new_modified)));
                    ui.end_row();
                });
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    for (label, a) in [
                        (tr!("Так", "Yes"), OverwriteAnswer::Yes),
                        (tr!("Так для всіх", "Yes to All"), OverwriteAnswer::YesToAll),
                        (tr!("Ні", "No"), OverwriteAnswer::No),
                        (tr!("Ні для всіх", "No to All"), OverwriteAnswer::NoToAll),
                        (tr!("Перейменувати", "Rename"), OverwriteAnswer::Rename),
                        (tr!("Перейменовувати всі", "Rename All"), OverwriteAnswer::RenameAll),
                        (tr!("Скасувати", "Cancel"), OverwriteAnswer::Cancel),
                    ] {
                        if ui.button(label).clicked() {
                            answer = Some(a);
                        }
                    }
                });
            }
        }
    });
    answer
}
