//! The editor of the maps of an edition.
//!
//! The maps are edited locally, then saved at once: the server replaces all the maps of the
//! edition in one operation, which happens entirely or not at all. While it runs, the operation
//! can be cancelled.

use std::time::{Duration, Instant};

use admin_proto::{
    events::{Edition, Event},
    maps::{
        EditionMap, EditionMapInput, EditionMapsChanged, ImportMxMappack, MapRef, MapSearchResult,
        MedalTimes, SetEditionMaps,
    },
    operation::{CancelOutcome, new_operation_id},
};
use eframe::egui;

use crate::{
    client::{ClientError, ClientResult, Session},
    task::{Spawner, Task, poll_slot},
    text::strip_styles,
    time,
};

/// What happened in the editor during a frame.
#[derive(Default)]
pub struct EditorResult {
    /// An error the main screen should look at, e.g. an expired session.
    pub error: Option<ClientError>,
    /// The maps of the edition changed on the server.
    pub changed: bool,
}

/// A map, as edited.
struct Row {
    map: MapRef,
    /// The name to show, without style codes.
    label: String,
    category: Option<String>,
    /// Champion, gold, silver, bronze, as typed.
    medals: [String; 4],
    original_map: String,
    transitive_save: bool,
    source: String,
    thumbnail_source: String,
    is_available: Option<bool>,
    is_disabled: bool,
    details_open: bool,
}

const MEDALS: [&str; 4] = ["Champion", "Gold", "Silver", "Bronze"];

impl Row {
    fn new(map: MapRef, label: String) -> Self {
        Self {
            map,
            label,
            category: None,
            medals: Default::default(),
            original_map: String::new(),
            transitive_save: true,
            source: String::new(),
            thumbnail_source: String::new(),
            is_available: None,
            is_disabled: false,
            details_open: false,
        }
    }

    fn from_map(map: &EditionMap) -> Self {
        let mut row = Self::new(MapRef::Uid(map.uid.clone()), strip_styles(&map.name));
        row.category = map.category.clone();
        if let Some(m) = map.medals {
            row.medals = [m.champion, m.gold, m.silver, m.bronze].map(time::format);
        }
        row.original_map = map.original_map_uid.clone().unwrap_or_default();
        row.transitive_save = map.transitive_save;
        row.source = map.source.clone().unwrap_or_default();
        row.thumbnail_source = map.thumbnail_source.clone().unwrap_or_default();
        row.is_available = map.is_available;
        row.is_disabled = map.is_disabled;
        row
    }

    fn id_text(&self) -> String {
        match &self.map {
            MapRef::Uid(uid) => uid.clone(),
            MapRef::MxId(id) => format!("MX {id}, added when saving"),
        }
    }

    fn medals(&self) -> Result<Option<MedalTimes>, String> {
        if self.medals.iter().all(|m| m.trim().is_empty()) {
            return Ok(None);
        }
        let mut times = [0; 4];
        for ((time, text), name) in times.iter_mut().zip(&self.medals).zip(MEDALS) {
            *time = time::parse(text).ok_or_else(|| {
                if text.trim().is_empty() {
                    "fill the 4 medal times, or none".to_owned()
                } else {
                    format!(
                        "invalid {} time `{}`: use m:ss.mmm",
                        name.to_lowercase(),
                        text.trim()
                    )
                }
            })?;
        }
        let [champion, gold, silver, bronze] = times;
        Ok(Some(MedalTimes {
            champion,
            gold,
            silver,
            bronze,
        }))
    }

    fn input(&self) -> Result<EditionMapInput, String> {
        let original_map = match self.original_map.trim() {
            "" => None,
            s => Some(parse_map_ref(s)?),
        };
        if self.is_available == Some(true) && self.is_disabled {
            return Err("a map can't be both shown as available and disabled".into());
        }
        let opt = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
        Ok(EditionMapInput {
            map: self.map.clone(),
            category: self.category.clone(),
            medals: self.medals()?,
            original_map,
            transitive_save: self.transitive_save,
            source: opt(&self.source),
            thumbnail_source: opt(&self.thumbnail_source),
            is_available: self.is_available,
            is_disabled: self.is_disabled,
        })
    }
}

/// Parses a map typed as its UID, or as `mx:<id>`.
fn parse_map_ref(s: &str) -> Result<MapRef, String> {
    match s.strip_prefix("mx:") {
        Some(id) => id
            .trim()
            .parse()
            .map(MapRef::MxId)
            .map_err(|_| format!("invalid MX ID `{id}`")),
        None => Ok(MapRef::Uid(s.to_owned())),
    }
}

/// An operation running on the server.
struct Running {
    op_id: String,
    label: &'static str,
    task: Task<ClientResult<EditionMapsChanged>>,
    cancel: Option<Task<ClientResult<CancelOutcome>>>,
    note: Option<String>,
    /// When a destructive operation really starts, after the grace the server gives to cancel it.
    starts_at: Option<Instant>,
}

#[derive(Default)]
struct Search {
    query: String,
    task: Option<Task<ClientResult<Vec<MapSearchResult>>>>,
    results: Vec<MapSearchResult>,
    error: Option<String>,
    mx_id: String,
}

/// The editor of the maps of an edition.
pub struct EditionEditor {
    handle: String,
    edition: Edition,
    rows: Vec<Row>,
    load: Option<Task<ClientResult<Vec<EditionMap>>>>,
    running: Option<Running>,
    dirty: bool,
    error: Option<String>,
    warnings: Vec<String>,
    notice: Option<String>,
    search: Search,
    import_mx_id: String,
    confirm: Option<Confirm>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Import,
    Clear,
}

impl EditionEditor {
    /// Opens the editor, and loads the maps of the edition.
    pub fn new(handle: String, edition: Edition, session: &Session, spawner: &Spawner) -> Self {
        let mut editor = Self {
            import_mx_id: edition.mx_id.map(|id| id.to_string()).unwrap_or_default(),
            handle,
            edition,
            rows: Vec::new(),
            load: None,
            running: None,
            dirty: false,
            error: None,
            warnings: Vec::new(),
            notice: None,
            search: Search::default(),
            confirm: None,
        };
        editor.reload(session, spawner);
        editor
    }

    fn reload(&mut self, session: &Session, spawner: &Spawner) {
        let session = session.clone();
        let (handle, id) = (self.handle.clone(), self.edition.id);
        self.load = Some(spawner.spawn(async move { session.edition_maps(&handle, id).await }));
    }

    /// The handle of the event.
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// The ID of the edition.
    pub fn edition_id(&self) -> u32 {
        self.edition.id
    }

    /// Whether the editor can be closed without losing anything.
    pub fn can_close(&self) -> bool {
        !self.dirty && self.running.is_none()
    }

    /// Tells the user why the editor can't be closed.
    pub fn warn_unsaved(&mut self) {
        self.notice = Some(if self.running.is_some() {
            "An operation is running: wait for it or cancel it first.".into()
        } else {
            "Save or revert the changes before opening another edition.".into()
        });
    }

    /// Takes the new version of the edition from the refreshed events.
    pub fn update_edition(&mut self, events: &[Event]) {
        if let Some(edition) = events
            .iter()
            .filter(|e| e.handle == self.handle)
            .flat_map(|e| &e.editions)
            .find(|e| e.id == self.edition.id)
        {
            self.edition = edition.clone();
        }
    }

    /// Starts an operation on the server: `f` gets the session and the ID of the operation.
    ///
    /// A `destructive` operation waits a little on the server before it starts, so that the user
    /// can still cancel it: a countdown is shown meanwhile.
    fn start<F>(
        &mut self,
        spawner: &Spawner,
        session: &Session,
        label: &'static str,
        destructive: bool,
        f: impl FnOnce(Session, String) -> F,
    ) where
        F: Future<Output = ClientResult<EditionMapsChanged>> + Send + 'static,
    {
        let op_id = new_operation_id();
        let starts_at = (destructive && !session.operation_grace.is_zero())
            .then(|| Instant::now() + session.operation_grace);
        let task = spawner.spawn(f(session.clone(), op_id.clone()));
        self.error = None;
        self.notice = None;
        self.warnings.clear();
        self.confirm = None;
        self.running = Some(Running {
            op_id,
            label,
            task,
            cancel: None,
            note: None,
            starts_at,
        });
    }

    fn poll(&mut self, result: &mut EditorResult) {
        if let Some(loaded) = poll_slot(&mut self.load) {
            match loaded {
                Ok(maps) => {
                    self.rows = maps.iter().map(Row::from_map).collect();
                    self.dirty = false;
                }
                Err(e) => {
                    self.error = Some(e.to_string());
                    result.error = Some(e);
                }
            }
        }

        let Some(running) = &mut self.running else {
            return;
        };
        if let Some(outcome) = poll_slot(&mut running.cancel) {
            running.note = Some(match outcome {
                Ok(CancelOutcome::Cancelled) => "Cancelling…".into(),
                Ok(CancelOutcome::TooLate) => {
                    "Too late to cancel: the change is being committed.".into()
                }
                Ok(CancelOutcome::NotFound) => "The operation already finished.".into(),
                Err(e) => format!("Couldn't cancel: {e}"),
            });
        }
        let Some(done) = running.task.poll() else {
            return;
        };
        let label = running.label;
        self.running = None;
        match done {
            Ok(changed) => {
                self.rows = changed.maps.iter().map(Row::from_map).collect();
                self.warnings = changed.warnings;
                self.dirty = false;
                self.notice = Some(format!("{label}: done, {} map(s).", self.rows.len()));
                result.changed = true;
            }
            Err(e) if e.is_cancelled() => {
                self.notice = Some(format!("{label}: cancelled, nothing was changed."));
            }
            Err(e) => {
                self.error = Some(format!("{label} failed, nothing was changed: {e}"));
                result.error = Some(e);
            }
        }
    }

    /// Shows the editor.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        spawner: &Spawner,
        session: &Session,
        can_manage: bool,
    ) -> EditorResult {
        let mut result = EditorResult::default();
        self.poll(&mut result);

        if let Some(task) = &mut self.search.task
            && let Some(found) = task.poll()
        {
            self.search.task = None;
            match found {
                Ok(results) => {
                    self.search.results = results;
                    self.search.error = None;
                }
                Err(e) => self.search.error = Some(e.to_string()),
            }
        }

        self.header(ui);
        ui.separator();
        if can_manage {
            self.toolbar(ui, spawner, session);
        }
        self.messages(ui);
        ui.separator();

        if can_manage {
            egui::Panel::right("add_maps")
                .default_size(320.0)
                .show(ui, |ui| self.add_panel(ui, spawner, session));
        }
        egui::CentralPanel::default().show(ui, |ui| self.maps(ui, can_manage));
        result
    }

    fn header(&self, ui: &mut egui::Ui) {
        let e = &self.edition;
        ui.horizontal(|ui| {
            ui.heading(format!("{} — #{} {}", self.handle, e.id, e.name));
            if let Some(subtitle) = &e.subtitle {
                ui.label(subtitle);
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "Starts {}",
                e.start_date.format("%Y-%m-%d %H:%M UTC")
            ));
            if let Some(mx_id) = e.mx_id {
                ui.separator();
                ui.label(format!("MX mappack {mx_id}"));
            }
            ui.separator();
            if e.categories.is_empty() {
                ui.label("No category");
            } else {
                ui.label(format!(
                    "Categories: {}",
                    e.categories
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        });
    }

    fn inputs(&self) -> Result<Vec<EditionMapInput>, String> {
        self.rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.input()
                    .map_err(|e| format!("map {} ({}): {e}", i + 1, row.label))
            })
            .collect()
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, spawner: &Spawner, session: &Session) {
        let busy = self.running.is_some() || self.load.is_some();
        let inputs = self.inputs();

        ui.horizontal(|ui| {
            let save = ui
                .add_enabled(
                    self.dirty && inputs.is_ok() && !busy,
                    egui::Button::new("💾 Save"),
                )
                .on_hover_text("Replace the maps of the edition by this list, all at once");
            if save.clicked()
                && let Ok(maps) = inputs.clone()
            {
                let (handle, id) = (self.handle.clone(), self.edition.id);
                self.start(
                    spawner,
                    session,
                    "Saving",
                    false,
                    |session, op| async move {
                        session
                            .set_edition_maps(&op, &handle, id, &SetEditionMaps { maps })
                            .await
                    },
                );
            }
            if ui
                .add_enabled(self.dirty && !busy, egui::Button::new("↺ Revert"))
                .clicked()
            {
                self.reload(session, spawner);
            }

            ui.separator();
            ui.label("MX mappack");
            ui.add(
                egui::TextEdit::singleline(&mut self.import_mx_id)
                    .desired_width(70.0)
                    .hint_text("ID"),
            );
            if ui
                .add_enabled(!busy, egui::Button::new("Import…"))
                .on_hover_text("Replace the maps of the edition by the maps of the MX mappack")
                .clicked()
            {
                self.confirm = Some(Confirm::Import);
            }
            ui.separator();
            if ui
                .add_enabled(
                    !busy && !self.rows.is_empty(),
                    egui::Button::new("Remove all…"),
                )
                .clicked()
            {
                self.confirm = Some(Confirm::Clear);
            }

            if let Some(running) = &mut self.running {
                ui.separator();
                let left = running
                    .starts_at
                    .map(|at| at.saturating_duration_since(Instant::now()))
                    .filter(|left| !left.is_zero() && running.cancel.is_none());
                match left {
                    Some(left) => {
                        ui.label(format!(
                            "{} in {} s…",
                            running.label,
                            left.as_secs_f32().ceil()
                        ));
                        ui.ctx()
                            .request_repaint_after(left.min(Duration::from_millis(250)));
                    }
                    None => {
                        ui.spinner();
                        ui.label(format!("{}…", running.label));
                    }
                }
                if ui
                    .add_enabled(running.cancel.is_none(), egui::Button::new("Cancel"))
                    .on_hover_text("Stop the operation: nothing will be changed")
                    .clicked()
                {
                    let (session, op) = (session.clone(), running.op_id.clone());
                    running.cancel = Some(spawner.spawn(async move { session.cancel(&op).await }));
                }
                if let Some(note) = &running.note {
                    ui.label(note);
                }
            } else if busy {
                ui.spinner();
            }
        });

        if let Err(error) = &inputs
            && self.dirty
        {
            ui.colored_label(ui.visuals().warn_fg_color, format!("Can't save: {error}"));
        }

        match self.confirm {
            Some(Confirm::Import) => {
                let mx_id = match self.import_mx_id.trim() {
                    "" => Ok(None),
                    id => id.parse::<i64>().map(Some),
                };
                ui.horizontal(|ui| {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "Replace all the maps of the edition by the maps of the mappack? \
                        Unsaved changes are lost.",
                    );
                    if ui
                        .add_enabled(mx_id.is_ok(), egui::Button::new("Import"))
                        .clicked()
                        && let Ok(mx_id) = mx_id
                    {
                        let (handle, id) = (self.handle.clone(), self.edition.id);
                        self.start(
                            spawner,
                            session,
                            "Importing",
                            true,
                            |session, op| async move {
                                session
                                    .import_mx_mappack(&op, &handle, id, &ImportMxMappack { mx_id })
                                    .await
                            },
                        );
                    }
                    if ui.button("Keep the maps").clicked() {
                        self.confirm = None;
                    }
                });
            }
            Some(Confirm::Clear) => {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "Remove every map from the edition?",
                    );
                    if ui.button("Remove all").clicked() {
                        let (handle, id) = (self.handle.clone(), self.edition.id);
                        self.start(
                            spawner,
                            session,
                            "Removing",
                            true,
                            |session, op| async move {
                                session.clear_edition_maps(&op, &handle, id).await
                            },
                        );
                    }
                    if ui.button("Keep the maps").clicked() {
                        self.confirm = None;
                    }
                });
            }
            None => {}
        }
    }

    fn messages(&self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(notice) = &self.notice {
            ui.label(notice);
        }
        for warning in &self.warnings {
            ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {warning}"));
        }
    }

    fn contains(&self, map: &MapRef) -> bool {
        self.rows.iter().any(|row| &row.map == map)
    }

    fn add_panel(&mut self, ui: &mut egui::Ui, spawner: &Spawner, session: &Session) {
        ui.heading("Add maps");
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.search.query)
                    .hint_text("name or UID")
                    .desired_width(200.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let query = self.search.query.trim().to_owned();
            if (ui
                .add_enabled(!query.is_empty(), egui::Button::new("Search"))
                .clicked()
                || enter)
                && !query.is_empty()
            {
                let session = session.clone();
                self.search.task =
                    Some(spawner.spawn(async move { session.search_maps(&query).await }));
            }
            if self.search.task.is_some() {
                ui.spinner();
            }
        });
        if let Some(error) = &self.search.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }

        let mut add = None;
        egui::ScrollArea::vertical()
            .id_salt("search_results")
            .max_height(ui.available_height() - 90.0)
            .show(ui, |ui| {
                for result in &self.search.results {
                    let map = MapRef::Uid(result.uid.clone());
                    let present = self.contains(&map);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!present, egui::Button::new("+").small())
                            .on_hover_text(if present {
                                "Already in the edition"
                            } else {
                                "Add"
                            })
                            .clicked()
                        {
                            add = Some(Row::new(map, strip_styles(&result.name)));
                        }
                        ui.vertical(|ui| {
                            ui.label(strip_styles(&result.name));
                            ui.weak(format!("by {} · {}", result.author_login, result.uid));
                        });
                    });
                }
            });

        ui.separator();
        ui.label("Or by its ManiaExchange ID, if the API doesn't know it yet:");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.search.mx_id)
                    .desired_width(100.0)
                    .hint_text("MX ID"),
            );
            let id = self.search.mx_id.trim().parse::<i64>().ok();
            let present = id.is_some_and(|id| self.contains(&MapRef::MxId(id)));
            if ui
                .add_enabled(id.is_some() && !present, egui::Button::new("Add"))
                .clicked()
                && let Some(id) = id
            {
                add = Some(Row::new(MapRef::MxId(id), format!("MX map {id}")));
                self.search.mx_id.clear();
            }
        });

        if let Some(row) = add {
            self.rows.push(row);
            self.dirty = true;
        }
    }

    fn maps(&mut self, ui: &mut egui::Ui, can_manage: bool) {
        if self.load.is_some() && self.rows.is_empty() {
            ui.spinner();
            return;
        }
        if self.rows.is_empty() {
            ui.label("No map in this edition yet.");
            if can_manage {
                ui.label("Search maps on the right, or import an MX mappack.");
            }
            return;
        }

        let categories = self.edition.categories.clone();
        let editable = can_manage && self.running.is_none();
        let len = self.rows.len();
        let mut action = None;
        let mut changed = false;

        egui::ScrollArea::vertical().id_salt("maps").show(ui, |ui| {
            for (i, row) in self.rows.iter_mut().enumerate() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.add_enabled_ui(editable, |ui| {
                        changed |= row_ui(ui, i, len, row, &categories, &mut action);
                    });
                });
            }
        });

        match action {
            Some(RowAction::Up(i)) if i > 0 => self.rows.swap(i, i - 1),
            Some(RowAction::Down(i)) if i + 1 < len => self.rows.swap(i, i + 1),
            Some(RowAction::Remove(i)) => {
                self.rows.remove(i);
            }
            _ => {}
        }
        if action.is_some() || changed {
            self.dirty = true;
        }
    }
}

enum RowAction {
    Up(usize),
    Down(usize),
    Remove(usize),
}

/// Shows a map, and returns whether it was edited.
fn row_ui(
    ui: &mut egui::Ui,
    i: usize,
    len: usize,
    row: &mut Row,
    categories: &[admin_proto::events::Category],
    action: &mut Option<RowAction>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(format!("{:>3}", i + 1));
        ui.vertical(|ui| {
            ui.strong(&row.label);
            ui.weak(row.id_text());
        });

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("🗑").on_hover_text("Remove").clicked() {
                *action = Some(RowAction::Remove(i));
            }
            if ui
                .add_enabled(i + 1 < len, egui::Button::new("⏷").small())
                .on_hover_text("Move down")
                .clicked()
            {
                *action = Some(RowAction::Down(i));
            }
            if ui
                .add_enabled(i > 0, egui::Button::new("⏶").small())
                .on_hover_text("Move up")
                .clicked()
            {
                *action = Some(RowAction::Up(i));
            }
            ui.toggle_value(&mut row.details_open, "More");
            changed |= ui.checkbox(&mut row.is_disabled, "Disabled").changed();

            if !categories.is_empty() {
                let selected = row
                    .category
                    .as_ref()
                    .and_then(|h| categories.iter().find(|c| &c.handle == h))
                    .map_or("No category", |c| c.name.as_str());
                egui::ComboBox::from_id_salt(("category", i))
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        changed |= ui
                            .selectable_value(&mut row.category, None, "No category")
                            .changed();
                        for category in categories {
                            changed |= ui
                                .selectable_value(
                                    &mut row.category,
                                    Some(category.handle.clone()),
                                    &category.name,
                                )
                                .changed();
                        }
                    });
            }
        });
    });

    ui.horizontal(|ui| {
        ui.add_space(28.0);
        for (text, name) in row.medals.iter_mut().zip(MEDALS) {
            ui.label(name);
            let valid = text.trim().is_empty() || time::parse(text).is_some();
            let mut edit = egui::TextEdit::singleline(text)
                .desired_width(70.0)
                .hint_text("m:ss.mmm");
            if !valid {
                edit = edit.text_color(ui.visuals().error_fg_color);
            }
            changed |= ui.add(edit).changed();
        }
    });

    match row.medals() {
        Ok(Some(medals)) => {
            for (worse, better) in medals.inconsistencies() {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("⚠ the {worse} time is better than the {better} time"),
                );
            }
        }
        Ok(None) => {}
        Err(e) => {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }

    if row.details_open {
        egui::Grid::new(("details", i))
            .num_columns(2)
            .show(ui, |ui| {
                ui.label("Original map");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut row.original_map)
                            .hint_text("UID, or mx:<ID>")
                            .desired_width(260.0),
                    )
                    .changed();
                ui.end_row();
                ui.label("");
                changed |= ui
                    .add_enabled(
                        !row.original_map.trim().is_empty(),
                        egui::Checkbox::new(
                            &mut row.transitive_save,
                            "Save the records of the original map on this map too",
                        ),
                    )
                    .changed();
                ui.end_row();
                ui.label("Map file URL");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut row.source)
                            .hint_text("by default, from MX")
                            .desired_width(260.0),
                    )
                    .changed();
                ui.end_row();
                ui.label("Thumbnail URL");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut row.thumbnail_source)
                            .hint_text("by default, from MX")
                            .desired_width(260.0),
                    )
                    .changed();
                ui.end_row();
                ui.label("Shown as");
                ui.horizontal(|ui| {
                    changed |= ui
                        .radio_value(&mut row.is_available, None, "default")
                        .changed();
                    changed |= ui
                        .radio_value(&mut row.is_available, Some(true), "available")
                        .changed();
                    changed |= ui
                        .radio_value(&mut row.is_available, Some(false), "unavailable")
                        .changed();
                });
                ui.end_row();
            });
        if let Err(e) = row.input() {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }
    changed
}
