//! The application: the login screen, then the main screen.

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{
    task::Spawner,
    ui::{
        login::{LoginOutcome, LoginScreen},
        main::{MainOutcome, MainScreen},
    },
};

const PREFS_KEY: &str = "prefs";

/// What the application remembers between runs. The key file itself is never copied: only its
/// path is remembered.
#[derive(Default, Serialize, Deserialize)]
pub struct Prefs {
    /// The path of the last key file used.
    pub key_path: String,
    /// The URL of the last server.
    pub server_url: String,
}

enum Screen {
    Login(LoginScreen),
    Main(Box<MainScreen>),
}

/// The application.
pub struct AdminApp {
    spawner: Spawner,
    prefs: Prefs,
    screen: Screen,
}

impl AdminApp {
    /// Builds the application.
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: tokio::runtime::Handle) -> Self {
        let prefs: Prefs = cc
            .storage
            .and_then(|storage| eframe::get_value(storage, PREFS_KEY))
            .unwrap_or_default();
        let spawner = Spawner::new(runtime, cc.egui_ctx.clone());
        Self {
            screen: Screen::Login(LoginScreen::new(&prefs, None)),
            spawner,
            prefs,
        }
    }
}

impl eframe::App for AdminApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        match &mut self.screen {
            Screen::Login(login) => {
                if let Some(LoginOutcome { session, prefs }) = login.ui(ui, &self.spawner) {
                    self.prefs = prefs;
                    self.screen = Screen::Main(Box::new(MainScreen::new(session, &self.spawner)));
                }
            }
            Screen::Main(main) => match main.ui(ui, &self.spawner) {
                None => {}
                Some(MainOutcome::LoggedOut(message)) => {
                    self.screen = Screen::Login(LoginScreen::new(&self.prefs, message));
                }
            },
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, PREFS_KEY, &self.prefs);
    }
}
