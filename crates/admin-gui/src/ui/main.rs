//! The main screen: the events on the left, the selected edition in the middle.

use admin_proto::{
    Permission,
    events::{CreateEdition, CreateEvent, Edition, Event, is_valid_event_handle},
    operation::new_operation_id,
};
use eframe::egui;

use crate::{
    client::{ClientError, ClientResult, Session},
    task::{Spawner, Task, poll_slot},
    ui::edition::EditionEditor,
};

/// What the main screen asks the application to do.
pub enum MainOutcome {
    /// The session ended, with an optional message for the login screen.
    LoggedOut(Option<String>),
}

struct NewEventForm {
    handle: String,
    cooldown: String,
    error: Option<String>,
    task: Option<Task<ClientResult<Event>>>,
}

struct NewEditionForm {
    handle: String,
    name: String,
    subtitle: String,
    start_date: String,
    mx_id: String,
    mx_secret: String,
    banner_img_url: String,
    banner2_img_url: String,
    save_non_event_record: bool,
    non_original_maps: bool,
    is_transparent: bool,
    error: Option<String>,
    task: Option<Task<ClientResult<Edition>>>,
}

impl NewEditionForm {
    fn new(handle: String) -> Self {
        Self {
            handle,
            name: String::new(),
            subtitle: String::new(),
            start_date: chrono::Utc::now().format("%Y-%m-%d %H:%M").to_string(),
            mx_id: String::new(),
            mx_secret: String::new(),
            banner_img_url: String::new(),
            banner2_img_url: String::new(),
            save_non_event_record: false,
            non_original_maps: false,
            is_transparent: false,
            error: None,
            task: None,
        }
    }

    fn body(&self) -> Result<CreateEdition, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("the name is empty".into());
        }
        let start_date =
            chrono::NaiveDateTime::parse_from_str(self.start_date.trim(), "%Y-%m-%d %H:%M")
                .map_err(|_| "the start date must look like 2026-12-01 18:00 (UTC)".to_owned())?
                .and_utc();
        let mx_id = match self.mx_id.trim() {
            "" => None,
            id => Some(
                id.parse()
                    .map_err(|_| "the MX ID must be a number".to_owned())?,
            ),
        };
        let opt = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
        Ok(CreateEdition {
            id: None,
            name: name.to_owned(),
            subtitle: opt(&self.subtitle),
            start_date,
            banner_img_url: opt(&self.banner_img_url),
            banner2_img_url: opt(&self.banner2_img_url),
            mx_id,
            mx_secret: opt(&self.mx_secret),
            ttl: None,
            save_non_event_record: self.save_non_event_record,
            non_original_maps: self.non_original_maps,
            is_transparent: self.is_transparent,
        })
    }
}

/// The main screen.
pub struct MainScreen {
    session: Session,
    events: Vec<Event>,
    events_task: Option<Task<ClientResult<Vec<Event>>>>,
    events_error: Option<String>,
    editor: Option<EditionEditor>,
    new_event: Option<NewEventForm>,
    new_edition: Option<NewEditionForm>,
    logout_task: Option<Task<ClientResult<()>>>,
}

impl MainScreen {
    /// Builds the screen, and loads the events.
    pub fn new(session: Session, spawner: &Spawner) -> Self {
        let mut screen = Self {
            session,
            events: Vec::new(),
            events_task: None,
            events_error: None,
            editor: None,
            new_event: None,
            new_edition: None,
            logout_task: None,
        };
        screen.refresh(spawner);
        screen
    }

    fn can_manage(&self) -> bool {
        self.session
            .me
            .permissions
            .contains(&Permission::ManageEvents)
    }

    fn refresh(&mut self, spawner: &Spawner) {
        let session = self.session.clone();
        self.events_task = Some(spawner.spawn(async move { session.events().await }));
    }

    /// Returns the outcome that ends the session, if the error means it's gone.
    fn check_session(error: &ClientError) -> Option<MainOutcome> {
        error
            .is_unauthorized()
            .then(|| MainOutcome::LoggedOut(Some(format!("{error}"))))
    }

    /// Shows the screen.
    pub fn ui(&mut self, ui: &mut egui::Ui, spawner: &Spawner) -> Option<MainOutcome> {
        if poll_slot(&mut self.logout_task).is_some() {
            return Some(MainOutcome::LoggedOut(Some("Logged out.".into())));
        }
        if let Some(result) = poll_slot(&mut self.events_task) {
            match result {
                Ok(events) => {
                    self.events = events;
                    self.events_error = None;
                    // The editor keeps the categories and the settings of its edition up to date.
                    if let Some(editor) = &mut self.editor {
                        editor.update_edition(&self.events);
                    }
                }
                Err(e) => {
                    if let Some(outcome) = Self::check_session(&e) {
                        return Some(outcome);
                    }
                    self.events_error = Some(e.to_string());
                }
            }
        }

        self.top_bar(ui, spawner);
        self.events_panel(ui, spawner);

        let mut outcome = None;
        egui::CentralPanel::default().show(ui, |ui| match &mut self.editor {
            Some(editor) => {
                let result = editor.ui(
                    ui,
                    spawner,
                    &self.session,
                    self.session
                        .me
                        .permissions
                        .contains(&Permission::ManageEvents),
                );
                if let Some(error) = result.error
                    && let Some(o) = Self::check_session(&error)
                {
                    outcome = Some(o);
                }
                if result.changed {
                    self.refresh(spawner);
                }
            }
            None => {
                ui.centered_and_justified(|ui| {
                    ui.label("Choose an edition on the left, or create one.");
                });
            }
        });

        self.new_event_window(ui, spawner);
        self.new_edition_window(ui, spawner);
        outcome
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, spawner: &Spawner) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Obstacle administration");
                ui.separator();
                ui.label(format!(
                    "{} ({}) on {}",
                    self.session.me.user,
                    self.session.me.role,
                    self.session.server_url()
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(self.logout_task.is_none(), egui::Button::new("Log out"))
                        .clicked()
                    {
                        let session = self.session.clone();
                        self.logout_task =
                            Some(spawner.spawn(async move { session.logout().await }));
                    }
                    if ui
                        .add_enabled(self.events_task.is_none(), egui::Button::new("⟳ Refresh"))
                        .clicked()
                    {
                        self.refresh(spawner);
                    }
                    if self.events_task.is_some() {
                        ui.spinner();
                    }
                });
            });
        });
    }

    fn events_panel(&mut self, ui: &mut egui::Ui, spawner: &Spawner) {
        let can_manage = self.can_manage();
        egui::Panel::left("events")
            .default_size(280.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Events");
                    if can_manage && ui.button("+ Event").clicked() {
                        self.new_event = Some(NewEventForm {
                            handle: String::new(),
                            cooldown: String::new(),
                            error: None,
                            task: None,
                        });
                    }
                });
                if let Some(error) = &self.events_error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                ui.separator();

                let selected = self
                    .editor
                    .as_ref()
                    .map(|e| (e.handle().to_owned(), e.edition_id()));
                let mut open = None;
                let mut new_edition = None;

                egui::ScrollArea::vertical().show(ui, |ui| {
                    if self.events.is_empty() && self.events_task.is_none() {
                        ui.label("No event yet.");
                    }
                    for event in &self.events {
                        egui::CollapsingHeader::new(&event.handle)
                            .id_salt(("event", &event.handle))
                            .default_open(
                                selected.as_ref().is_some_and(|(h, _)| h == &event.handle),
                            )
                            .show(ui, |ui| {
                                for edition in &event.editions {
                                    let is_selected = selected.as_ref().is_some_and(|(h, id)| {
                                        h == &event.handle && *id == edition.id
                                    });
                                    let label = format!(
                                        "#{} {} ({} map{})",
                                        edition.id,
                                        edition.name,
                                        edition.map_count,
                                        if edition.map_count == 1 { "" } else { "s" }
                                    );
                                    if ui.selectable_label(is_selected, label).clicked() {
                                        open = Some((event.handle.clone(), edition.clone()));
                                    }
                                }
                                if event.editions.is_empty() {
                                    ui.weak("No edition yet.");
                                }
                                if can_manage && ui.small_button("+ Edition").clicked() {
                                    new_edition = Some(event.handle.clone());
                                }
                            });
                    }
                });

                if let Some((handle, edition)) = open {
                    let switch = match &self.editor {
                        // Don't drop unsaved changes, or a running operation, silently.
                        Some(editor) => editor.can_close(),
                        None => true,
                    };
                    if switch {
                        self.editor =
                            Some(EditionEditor::new(handle, edition, &self.session, spawner));
                    } else if let Some(editor) = &mut self.editor {
                        editor.warn_unsaved();
                    }
                }
                if let Some(handle) = new_edition {
                    self.new_edition = Some(NewEditionForm::new(handle));
                }
            });
    }

    fn new_event_window(&mut self, ui: &mut egui::Ui, spawner: &Spawner) {
        let Some(form) = &mut self.new_event else {
            return;
        };
        if let Some(result) = poll_slot(&mut form.task) {
            match result {
                Ok(_) => {
                    self.new_event = None;
                    self.refresh(spawner);
                    return;
                }
                Err(e) => form.error = Some(e.to_string()),
            }
        }

        let mut close = false;
        egui::Window::new("New event")
            .collapsible(false)
            .resizable(false)
            .show(ui.ctx(), |ui| {
                egui::Grid::new("new_event").num_columns(2).show(ui, |ui| {
                    ui.label("Handle");
                    ui.add(
                        egui::TextEdit::singleline(&mut form.handle)
                            .hint_text("e.g. winter-campaign"),
                    );
                    ui.end_row();
                    ui.label("Cooldown");
                    ui.add(egui::TextEdit::singleline(&mut form.cooldown).hint_text("optional"));
                    ui.end_row();
                });
                ui.weak("The handle appears in the URLs: lowercase letters, digits, - and _.");

                let handle_ok = is_valid_event_handle(form.handle.trim());
                let cooldown = match form.cooldown.trim() {
                    "" => Ok(None),
                    c => c.parse::<u32>().map(Some).map_err(|_| ()),
                };
                if !form.handle.is_empty() && !handle_ok {
                    ui.colored_label(ui.visuals().warn_fg_color, "Invalid handle.");
                }
                if cooldown.is_err() {
                    ui.colored_label(ui.visuals().warn_fg_color, "The cooldown must be a number.");
                }
                if let Some(error) = &form.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }

                ui.horizontal(|ui| {
                    let busy = form.task.is_some();
                    if ui
                        .add_enabled(
                            handle_ok && cooldown.is_ok() && !busy,
                            egui::Button::new("Create"),
                        )
                        .clicked()
                        && let Ok(cooldown) = cooldown
                    {
                        let body = CreateEvent {
                            handle: form.handle.trim().to_owned(),
                            cooldown,
                        };
                        let session = self.session.clone();
                        form.error = None;
                        form.task = Some(spawner.spawn(async move {
                            session.create_event(&new_operation_id(), &body).await
                        }));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Cancel")).clicked() {
                        close = true;
                    }
                    if busy {
                        ui.spinner();
                    }
                });
            });
        if close {
            self.new_event = None;
        }
    }

    fn new_edition_window(&mut self, ui: &mut egui::Ui, spawner: &Spawner) {
        let Some(form) = &mut self.new_edition else {
            return;
        };
        if let Some(result) = poll_slot(&mut form.task) {
            match result {
                Ok(edition) => {
                    let handle = form.handle.clone();
                    self.new_edition = None;
                    self.refresh(spawner);
                    let can_switch = self.editor.as_ref().is_none_or(EditionEditor::can_close);
                    if can_switch {
                        self.editor =
                            Some(EditionEditor::new(handle, edition, &self.session, spawner));
                    }
                    return;
                }
                Err(e) => form.error = Some(e.to_string()),
            }
        }

        let mut close = false;
        egui::Window::new(format!("New edition of {}", form.handle))
            .collapsible(false)
            .resizable(false)
            .show(ui.ctx(), |ui| {
                egui::Grid::new("new_edition")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.text_edit_singleline(&mut form.name);
                        ui.end_row();
                        ui.label("Subtitle");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.subtitle).hint_text("optional"),
                        );
                        ui.end_row();
                        ui.label("Start (UTC)");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.start_date)
                                .hint_text("2026-12-01 18:00"),
                        );
                        ui.end_row();
                        ui.label("MX mappack ID");
                        ui.add(egui::TextEdit::singleline(&mut form.mx_id).hint_text("optional"));
                        ui.end_row();
                        ui.label("MX mappack secret");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.mx_secret)
                                .hint_text("if the mappack is unlisted")
                                .password(true),
                        );
                        ui.end_row();
                        ui.label("Banner URL");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.banner_img_url)
                                .hint_text("optional"),
                        );
                        ui.end_row();
                        ui.label("Small banner URL");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.banner2_img_url)
                                .hint_text("optional"),
                        );
                        ui.end_row();
                    });
                ui.checkbox(
                    &mut form.save_non_event_record,
                    "Save the records made outside the event",
                );
                ui.checkbox(
                    &mut form.non_original_maps,
                    "The edition has no original maps",
                );
                ui.checkbox(
                    &mut form.is_transparent,
                    "Transparent: every record on its maps counts",
                );

                let body = form.body();
                if let Err(error) = &body
                    && !form.name.is_empty()
                {
                    ui.colored_label(ui.visuals().warn_fg_color, error);
                }
                if let Some(error) = &form.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }

                ui.horizontal(|ui| {
                    let busy = form.task.is_some();
                    if ui
                        .add_enabled(body.is_ok() && !busy, egui::Button::new("Create"))
                        .clicked()
                        && let Ok(body) = body
                    {
                        let session = self.session.clone();
                        let handle = form.handle.clone();
                        form.error = None;
                        form.task = Some(spawner.spawn(async move {
                            session
                                .create_edition(&new_operation_id(), &handle, &body)
                                .await
                        }));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Cancel")).clicked() {
                        close = true;
                    }
                    if busy {
                        ui.spinner();
                    }
                });
            });
        if close {
            self.new_edition = None;
        }
    }
}
