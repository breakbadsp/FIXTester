use egui::{self, RichText};
use fixtester_desktop::design::field;
use fixtester_desktop::model::templates::{
    WorkspaceLayout, export_templates_json, import_templates_json,
};

use super::{Workspace, submit};

impl Workspace {
    pub(super) fn save_layout_dialog(&mut self, ui: &mut egui::Ui, name: &mut String) -> bool {
        ui.label("Save the current dock position, splitter sizes, and visible fields as a layout template.");
        ui.add(
            egui::TextEdit::singleline(name)
                .desired_width(field::XXL)
                .char_limit(64)
                .hint_text("e.g. My QA 3-Column"),
        );
        match submit(ui, &self.palette(), "Save layout") {
            Some(false) => false,
            Some(true) => {
                let saved = WorkspaceLayout {
                    id: None,
                    name: name.trim().to_owned(),
                    ..self.layout.clone()
                };
                match self.store.save_workspace_layout(&saved) {
                    Ok(_) => {
                        self.layout.name = saved.name;
                        self.persist_active_layout();
                        self.reload_templates();
                        self.notice = "Saved workspace layout.".into();
                        false
                    }
                    Err(error) => {
                        self.notice = error.to_string();
                        true
                    }
                }
            }
            None => true,
        }
    }

    pub(super) fn export_templates_dialog(&mut self, ui: &mut egui::Ui, path: &mut String) -> bool {
        ui.label("Export all saved order templates to a portable JSON file.");
        ui.add(
            egui::TextEdit::singleline(path)
                .desired_width(field::XXL)
                .char_limit(4096)
                .hint_text("Path to templates.json"),
        );
        match submit(ui, &self.palette(), "Export JSON") {
            Some(false) => false,
            Some(true) => {
                let target = path.trim();
                if target.is_empty() {
                    self.notice = "Enter a destination file path.".into();
                    return true;
                }
                let json = export_templates_json(&self.order_templates);
                match std::fs::write(target, json) {
                    Ok(()) => {
                        self.notice =
                            format!("Exported {} order templates.", self.order_templates.len());
                        false
                    }
                    Err(error) => {
                        self.notice = error.to_string();
                        true
                    }
                }
            }
            None => true,
        }
    }

    pub(super) fn import_templates_dialog(&mut self, ui: &mut egui::Ui, path: &mut String) -> bool {
        let p = self.palette();
        ui.label("Import order templates from a FIXTester templates JSON file.");
        ui.label(
            RichText::new("Existing templates with the same name are updated.")
                .small()
                .color(p.muted),
        );
        ui.add(
            egui::TextEdit::singleline(path)
                .desired_width(field::XXL)
                .char_limit(4096)
                .hint_text("Path to templates.json"),
        );
        match submit(ui, &self.palette(), "Import JSON") {
            Some(false) => false,
            Some(true) => {
                let target = path.trim();
                let result = std::fs::read_to_string(target)
                    .map_err(fixtester_desktop::Error::from)
                    .and_then(|text| import_templates_json(&text))
                    .and_then(|items| {
                        for tpl in &items {
                            self.store.save_order_template(tpl)?;
                        }
                        Ok(items.len())
                    });
                match result {
                    Ok(count) => {
                        self.reload_templates();
                        self.notice = format!("Imported {count} order templates.");
                        false
                    }
                    Err(error) => {
                        self.notice = error.to_string();
                        true
                    }
                }
            }
            None => true,
        }
    }
}
