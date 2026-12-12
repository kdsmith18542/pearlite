//! Keys: create an ML-DSA-44 key, save it with the shared 0600 + fsync writer,
//! or load an existing key file (with the owner-only permission check).
//!
//! The seed is never displayed and never exported. It exists in memory only as
//! a zeroizing copy, and in the file the user chose.

use crate::app::{loaded_key, WalletApp};
use crate::theme;
use eframe::egui::{self, RichText};
use utxo::SigningKey;
use zeroize::Zeroizing;

/// Marker used when a freshly generated key has not been written anywhere.
pub(crate) const UNSAVED: &str = "not saved to disk";

impl WalletApp {
    pub(crate) fn ui_keys(&mut self, ui: &mut egui::Ui) {
        theme::screen_title(
            ui,
            "Keys",
            "Keys are ML-DSA-44 (FIPS 204) seeds in a file you own. This wallet never \
             shows or exports the seed; back the file up yourself.",
        );

        match &self.key {
            Some(key) => {
                let address = hex::encode(key.address);
                let source = key.source.clone();
                theme::card_frame().show(ui, |ui| {
                    theme::label_caps(ui, "current key");
                    Self::copy_row(ui, "address", &address);
                    ui.add_space(6.0);
                    if source == UNSAVED {
                        theme::error_line(
                            ui,
                            "This key is only in memory. Save it before closing the app.",
                        );
                    } else {
                        theme::muted(ui, &format!("key file: {source}"));
                    }
                });
            }
            None => {
                theme::card_frame().show(ui, |ui| {
                    theme::label_caps(ui, "no key loaded");
                    theme::muted(
                        ui,
                        "Create a new key or open a key file from `wallet keygen`. Nothing \
                         leaves this machine.",
                    );
                });
            }
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if theme::primary_button(ui, "Create new key").clicked() {
                self.create_key();
            }
            if theme::quiet_button(ui, "Open key file...").clicked() {
                self.open_key();
            }
            let unsaved = self
                .key
                .as_ref()
                .map(|key| key.source == UNSAVED)
                .unwrap_or(false);
            if unsaved && theme::quiet_button(ui, "Save key...").clicked() {
                self.save_current_key();
            }
        });

        if let Some(note) = &self.keys_note {
            ui.add_space(10.0);
            theme::success_line(ui, note);
        }
        if let Some(err) = &self.keys_error {
            ui.add_space(10.0);
            theme::error_line(ui, err);
        }

        ui.add_space(14.0);
        theme::muted(
            ui,
            "The key file is created with mode 0600, fsynced, and never overwritten. \
             A file readable by other users is refused when loading.",
        );
    }

    fn create_key(&mut self) {
        self.keys_note = None;
        self.keys_error = None;
        // A fresh ML-DSA-44 keypair from the OS random source.
        let key = SigningKey::generate();
        let mut loaded = loaded_key(&key, UNSAVED.to_string());
        // Hex encoding goes straight into the dialog handler; it zeroizes on drop.
        let secret = wallet::secret_hex(&key);
        drop(key);

        let chosen = rfd::FileDialog::new()
            .set_title("Save Pearlite secret key")
            .set_file_name("pearlite-key.key")
            .add_filter("Pearlite key", &["key", "txt"])
            .save_file();

        match chosen {
            Some(path) => match wallet::write_secret_file(&path, &secret) {
                Ok(()) => {
                    let shown_path = path.display().to_string();
                    loaded.source = shown_path.clone();
                    let address = hex::encode(loaded.address);
                    self.log(format!(
                        "created key {} and saved it to {shown_path}",
                        crate::model::short_hex(&address)
                    ));
                    self.key = Some(loaded);
                    self.keys_note = Some(format!("Saved secret key to {shown_path}"));
                }
                Err(err) => {
                    // The key stays usable in memory, but say plainly that it is
                    // not on disk.
                    let address = hex::encode(loaded.address);
                    self.key = Some(loaded);
                    self.keys_error = Some(format!(
                        "Could not write the key file: {err}. The key is in memory only; \
                         use Save key... to try another path."
                    ));
                    self.log(format!(
                        "could not save the new key {}: {err}",
                        crate::model::short_hex(&address)
                    ));
                }
            },
            None => {
                let address = hex::encode(loaded.address);
                self.key = Some(loaded);
                self.keys_note = Some(
                    "No file chosen. The key is in memory only; use Save key... before closing."
                        .to_string(),
                );
                self.log(format!(
                    "created key {} (not saved)",
                    crate::model::short_hex(&address)
                ));
            }
        }
    }

    fn open_key(&mut self) {
        self.keys_note = None;
        self.keys_error = None;
        let Some(path) = rfd::FileDialog::new()
            .set_title("Open Pearlite key file")
            .add_filter("Pearlite key", &["key", "txt"])
            .pick_file()
        else {
            return;
        };
        let path_text = path.to_string_lossy().into_owned();
        match wallet::load_key(&path_text) {
            Ok(key) => {
                let loaded = loaded_key(&key, path_text.clone());
                let address = crate::model::short_hex(&hex::encode(loaded.address));
                self.key = Some(loaded);
                self.log(format!("loaded key {address} from {path_text}"));
                self.keys_note = Some(format!("Loaded key from {path_text}"));
                self.refresh_overview();
            }
            Err(err) => {
                self.keys_error = Some(err.to_string());
                self.log(format!("could not load a key: {err}"));
            }
        }
    }

    fn save_current_key(&mut self) {
        let Some(seed) = self.key.as_ref().map(|key| *key.seed) else {
            return;
        };
        // Re-encode the seed for the writer, then drop the zeroizing copy.
        let secret = Zeroizing::new(hex::encode(seed));
        let Some(path) = rfd::FileDialog::new()
            .set_title("Save Pearlite secret key")
            .set_file_name("pearlite-key.key")
            .add_filter("Pearlite key", &["key", "txt"])
            .save_file()
        else {
            return;
        };
        match wallet::write_secret_file(&path, &secret) {
            Ok(()) => {
                let shown_path = path.display().to_string();
                if let Some(key) = self.key.as_mut() {
                    key.source = shown_path.clone();
                }
                self.keys_note = Some(format!("Saved secret key to {shown_path}"));
                self.keys_error = None;
                self.log(format!("saved the current key to {shown_path}"));
            }
            Err(err) => {
                self.keys_error = Some(format!("Could not write the key file: {err}"));
            }
        }
    }
}

impl WalletApp {
    /// Short description of the key state for other screens.
    pub(crate) fn key_hint(ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Load or create a key on the Keys page first.")
                .size(13.0)
                .color(theme::MUTED),
        );
    }
}
