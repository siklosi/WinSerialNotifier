//! Serial-port menu plan.
//!
//! The tray menu is described as data *first*: [`plan_menu`] turns the current
//! [`TrayModel`] into a tree of [`MenuNode`]s, which is then realised into Win32
//! menu handles. Splitting it this way keeps the ordering, labels and check
//! states unit-testable without a message loop, and makes the window procedure
//! short.
//!
//! The plan is rebuilt every time the menu opens, so it always reflects the live
//! set of ports (most recently attached first), the configured launchers and the
//! current toggles.

use crate::tray::{LauncherEntry, PortEntry, TrayModel, TrayAction};

/// One entry of the tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuNode {
    /// A clickable command.
    Item { label: String, action: TrayAction },
    /// A clickable command with a check mark.
    Checked {
        label: String,
        action: TrayAction,
        checked: bool,
    },
    /// An informational, non-clickable line.
    Disabled(String),
    Separator,
    /// A nested menu.
    Submenu {
        label: String,
        children: Vec<MenuNode>,
    },
}

impl MenuNode {
    /// Text shown for this node (empty for separators). Used by the tests to
    /// assert the menu shape; the Win32 realiser reads the fields directly.
    #[cfg(test)]
    pub fn label(&self) -> &str {
        match self {
            MenuNode::Item { label, .. } | MenuNode::Checked { label, .. } => label,
            MenuNode::Disabled(label) => label,
            MenuNode::Submenu { label, .. } => label,
            MenuNode::Separator => "",
        }
    }
}

/// Shorten text for a menu line.
pub fn truncate(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Build the complete menu tree for the given state.
pub fn plan_menu(model: &TrayModel) -> Vec<MenuNode> {
    let mut nodes: Vec<MenuNode> = Vec::new();

    // Header: what the application is doing right now.
    let header = match model.ports.len() {
        0 => format!("{} — no serial ports", crate::config::APP_NAME),
        1 => format!("{} — 1 serial port", crate::config::APP_NAME),
        count => format!("{} — {count} serial ports", crate::config::APP_NAME),
    };
    nodes.push(MenuNode::Disabled(header));
    if let Some(status) = model.status.as_deref().filter(|status| !status.is_empty()) {
        nodes.push(MenuNode::Disabled(truncate(status, 70)));
    }
    nodes.push(MenuNode::Separator);

    // One submenu per connected port, newest first (the model is pre-sorted).
    if model.ports.is_empty() {
        nodes.push(MenuNode::Disabled("No serial ports connected".to_string()));
    } else {
        for port in &model.ports {
            nodes.push(MenuNode::Submenu {
                label: menu_label(port),
                children: plan_port_submenu(port, &model.launchers),
            });
        }
    }

    nodes.push(MenuNode::Separator);
    nodes.push(MenuNode::Item {
        label: "Settings & Launchers…".to_string(),
        action: TrayAction::OpenSettings,
    });
    nodes.push(MenuNode::Checked {
        label: "Pause Notifications".to_string(),
        action: TrayAction::TogglePause,
        checked: model.paused,
    });
    nodes.push(MenuNode::Checked {
        label: "Run at Windows Startup".to_string(),
        action: TrayAction::ToggleStartup,
        checked: model.run_at_startup,
    });
    nodes.push(MenuNode::Separator);
    nodes.push(MenuNode::Item {
        label: "Open Configuration Folder".to_string(),
        action: TrayAction::OpenConfigFolder,
    });
    nodes.push(MenuNode::Item {
        label: "Exit".to_string(),
        action: TrayAction::Exit,
    });

    nodes
}

/// `[Scope] COM11 — CP210x USB to UART Bridge (COM11)`, truncated for the menu.
fn menu_label(port: &PortEntry) -> String {
    let name = if port.label.trim().is_empty() {
        format!("{} — {}", port.port, port.friendly_name)
    } else {
        format!(
            "[{}] {} — {}",
            port.label.trim(),
            port.port,
            port.friendly_name
        )
    };
    truncate(&name, 62)
}

fn plan_port_submenu(port: &PortEntry, launchers: &[LauncherEntry]) -> Vec<MenuNode> {
    let mut children: Vec<MenuNode> = Vec::new();

    if launchers.is_empty() {
        children.push(MenuNode::Disabled("No launchers configured".to_string()));
    } else {
        for launcher in launchers {
            children.push(MenuNode::Item {
                label: format!("Open in {}", truncate(&launcher.name, 40)),
                action: TrayAction::Launch {
                    port: port.port.clone(),
                    launcher_id: launcher.id.clone(),
                },
            });
        }
    }

    children.push(MenuNode::Separator);
    if !port.vid_pid.is_empty() {
        children.push(MenuNode::Disabled(port.vid_pid.clone()));
    }
    children.push(MenuNode::Item {
        label: format!("Copy “{}”", port.port),
        action: TrayAction::CopyPort(port.port.clone()),
    });
    children.push(MenuNode::Item {
        label: "Rename / Set Custom Label…".to_string(),
        action: TrayAction::Rename(port.port.clone()),
    });

    children
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(ports: Vec<PortEntry>, launchers: Vec<LauncherEntry>) -> TrayModel {
        TrayModel {
            ports,
            launchers,
            paused: false,
            run_at_startup: true,
            status: None,
        }
    }

    fn port(name: &str, label: &str) -> PortEntry {
        PortEntry {
            port: name.to_string(),
            label: label.to_string(),
            friendly_name: format!("USB Serial Device ({name})"),
            vid_pid: "VID_303A&PID_1001".to_string(),
        }
    }

    #[test]
    fn menu_has_header_ports_and_globals_in_order() {
        let nodes = plan_menu(&model(
            vec![port("COM13", "Scope"), port("COM1", "")],
            vec![LauncherEntry {
                id: "a".into(),
                name: "Windows Terminal".into(),
            }],
        ));
        assert!(matches!(&nodes[0], MenuNode::Disabled(text) if text.contains("2 serial ports")));
        assert!(matches!(&nodes[2], MenuNode::Submenu { label, .. } if label.starts_with("[Scope] COM13")));
        assert!(matches!(&nodes[3], MenuNode::Submenu { label, .. } if label.starts_with("COM1 —")));
        let labels: Vec<&str> = nodes.iter().map(|node| node.label()).collect();
        assert!(labels.contains(&"Settings & Launchers…"));
        assert!(labels.contains(&"Pause Notifications"));
        assert!(labels.contains(&"Run at Windows Startup"));
        assert!(labels.contains(&"Open Configuration Folder"));
        assert_eq!(labels.last().copied(), Some("Exit"));
    }

    #[test]
    fn empty_state_is_explicit() {
        let nodes = plan_menu(&model(Vec::new(), Vec::new()));
        assert!(matches!(&nodes[0], MenuNode::Disabled(text) if text.ends_with("no serial ports")));
        assert!(nodes
            .iter()
            .any(|node| matches!(node, MenuNode::Disabled(text) if text == "No serial ports connected")));
    }

    #[test]
    fn port_submenu_lists_launchers_copy_and_rename() {
        let nodes = plan_menu(&model(
            vec![port("COM13", "")],
            vec![
                LauncherEntry { id: "a".into(), name: "Windows Terminal".into() },
                LauncherEntry { id: "b".into(), name: "PuTTY (115200)".into() },
            ],
        ));
        let MenuNode::Submenu { children, .. } = &nodes[2] else {
            panic!("expected a submenu at index 2");
        };
        assert_eq!(children[0].label(), "Open in Windows Terminal");
        assert!(matches!(&children[0], MenuNode::Item { action: TrayAction::Launch { port, launcher_id }, .. } if port == "COM13" && launcher_id == "a"));
        assert_eq!(children[1].label(), "Open in PuTTY (115200)");
        assert!(children.iter().any(|c| matches!(c, MenuNode::Disabled(t) if t == "VID_303A&PID_1001")));
        assert!(children.iter().any(|c| c.label() == "Copy “COM13”"));
        assert!(children.iter().any(|c| c.label() == "Rename / Set Custom Label…"));
    }

    #[test]
    fn pause_and_startup_reflect_state() {
        let mut state = model(Vec::new(), Vec::new());
        state.paused = true;
        state.run_at_startup = false;
        let nodes = plan_menu(&state);
        let pause = nodes
            .iter()
            .find(|node| node.label() == "Pause Notifications")
            .unwrap();
        assert!(matches!(pause, MenuNode::Checked { checked: true, .. }));
        let startup = nodes
            .iter()
            .find(|node| node.label() == "Run at Windows Startup")
            .unwrap();
        assert!(matches!(startup, MenuNode::Checked { checked: false, .. }));
    }

    #[test]
    fn status_line_is_shown_when_notifications_are_unavailable() {
        let mut state = model(Vec::new(), Vec::new());
        state.status = Some("Toasts unavailable: blocked by policy".to_string());
        let nodes = plan_menu(&state);
        assert!(matches!(&nodes[1], MenuNode::Disabled(text) if text.contains("Toasts unavailable")));
    }

    #[test]
    fn long_labels_are_truncated() {
        let nodes = plan_menu(&model(
            vec![PortEntry {
                port: "COM7".into(),
                label: "x".repeat(80),
                friendly_name: "y".repeat(80),
                vid_pid: String::new(),
            }],
            Vec::new(),
        ));
        let MenuNode::Submenu { label, .. } = &nodes[2] else {
            panic!("expected submenu");
        };
        assert!(label.chars().count() <= 62);
        assert!(label.ends_with('…'));
    }
}
