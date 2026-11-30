//! The login screen.

use admin_proto::key::KeyFile;
use eframe::egui;

use crate::{
    app::Prefs,
    client::{self, ClientResult, Session},
    task::{Spawner, Task, poll_slot},
};

/// The result of a successful login.
pub struct LoginOutcome {
    /// The new session.
    pub session: Session,
    /// The preferences to remember.
    pub prefs: Prefs,
}

/// The login screen.
pub struct LoginScreen {
    key_path: String,
    server_url: String,
    key_file: Result<KeyFile, String>,
    message: Option<String>,
    error: Option<String>,
    task: Option<Task<ClientResult<Session>>>,
}

fn read_key_file(path: &str) -> Result<KeyFile, String> {
    if path.trim().is_empty() {
        return Err("choose the key file an admin gave you".into());
    }
    let content =
        std::fs::read_to_string(path.trim()).map_err(|e| format!("can't read it: {e}"))?;
    KeyFile::parse(&content).map_err(|e| e.to_string())
}

impl LoginScreen {
    /// Builds the screen, with an optional message, e.g. why the session ended.
    pub fn new(prefs: &Prefs, message: Option<String>) -> Self {
        let mut screen = Self {
            key_path: prefs.key_path.clone(),
            server_url: prefs.server_url.clone(),
            key_file: Err(String::new()),
            message,
            error: None,
            task: None,
        };
        screen.load_key_file();
        screen
    }

    fn load_key_file(&mut self) {
        self.key_file = read_key_file(&self.key_path);
        if let Ok(file) = &self.key_file
            && self.server_url.trim().is_empty()
            && let Some(url) = &file.server_url
        {
            self.server_url = url.clone();
        }
    }

    /// Shows the screen, and returns the session once logged in.
    pub fn ui(&mut self, ui: &mut egui::Ui, spawner: &Spawner) -> Option<LoginOutcome> {
        if let Some(result) = poll_slot(&mut self.task) {
            match result {
                Ok(session) => {
                    return Some(LoginOutcome {
                        session,
                        prefs: Prefs {
                            key_path: self.key_path.trim().to_owned(),
                            server_url: self.server_url.trim().to_owned(),
                        },
                    });
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.2);
                ui.heading("Obstacle administration");
                ui.add_space(16.0);
            });

            let width = 520.0f32.min(ui.available_width());
            ui.horizontal(|ui| {
                // Centers the form under the title.
                ui.add_space((ui.available_width() - width).max(0.0) / 2.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| self.form(ui, spawner),
                );
            });
        });
        None
    }

    fn form(&mut self, ui: &mut egui::Ui, spawner: &Spawner) {
        if let Some(message) = &self.message {
            ui.label(message);
            ui.add_space(8.0);
        }

        egui::Grid::new("login")
            .num_columns(2)
            .spacing([8.0, 8.0])
            .show(ui, |ui| {
                ui.label("Key file");
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.key_path)
                            .hint_text("path to your key file (.json)")
                            .desired_width(340.0),
                    );
                    if edit.lost_focus() || edit.changed() {
                        self.load_key_file();
                    }
                    if ui.button("Browse…").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Key file", &["json"])
                            .pick_file()
                    {
                        self.key_path = path.display().to_string();
                        self.load_key_file();
                    }
                });
                ui.end_row();

                ui.label("");
                match &self.key_file {
                    Ok(file) => ui.label(format!("User: {}", file.user)),
                    Err(e) if e.is_empty() => ui.label(""),
                    Err(e) => ui.colored_label(ui.visuals().warn_fg_color, e),
                };
                ui.end_row();

                ui.label("Server");
                ui.add(
                    egui::TextEdit::singleline(&mut self.server_url)
                        .hint_text("https://admin.example.com")
                        .desired_width(340.0),
                );
                ui.end_row();
            });

        ui.add_space(12.0);
        let busy = self.task.is_some();
        let ready = self.key_file.is_ok() && !self.server_url.trim().is_empty();
        ui.horizontal(|ui| {
            let clicked = ui
                .add_enabled(ready && !busy, egui::Button::new("Log in"))
                .clicked();
            let enter = ready && !busy && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (clicked || enter)
                && let Ok(file) = self.key_file.clone()
            {
                self.error = None;
                let url = self.server_url.trim().to_owned();
                self.task = Some(spawner.spawn(async move { client::login(&url, &file).await }));
            }
            if busy {
                ui.spinner();
            }
        });

        if let Some(error) = &self.error {
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }
}
