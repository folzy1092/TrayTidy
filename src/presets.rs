use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Blacklist,
    Whitelist,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Rules {
    pub mode: Mode,
    pub keys: HashSet<String>,
}

impl Rules {
    pub fn hides(&self, exe: &str, icon: &str) -> bool {
        let selected = self.keys.contains(exe) || self.keys.contains(icon);
        match self.mode {
            Mode::Blacklist => selected,
            Mode::Whitelist => !selected,
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Presets {
    pub active: Option<String>,
    pub named: BTreeMap<String, Rules>,
}

impl Presets {
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let data = serde_json::to_vec_pretty(self)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let pending = path.with_extension("tmp");
        std::fs::write(&pending, data)?;
        std::fs::rename(pending, path)
    }

    pub fn active_rules(&self) -> Option<&Rules> {
        self.active.as_ref().and_then(|name| self.named.get(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_matches_apps_and_individual_icons() {
        let rules = Rules {
            mode: Mode::Whitelist,
            keys: HashSet::from(["discord.exe".into(), "steam.exe|1".into()]),
        };
        assert!(!rules.hides("discord.exe", "discord.exe|0"));
        assert!(!rules.hides("steam.exe", "steam.exe|1"));
        assert!(rules.hides("steam.exe", "steam.exe|0"));
        assert!(rules.hides("sonar.exe", "sonar.exe|0"));
    }

    #[test]
    fn active_preset_survives_serialization() {
        let presets = Presets {
            active: Some("Игры".into()),
            named: BTreeMap::from([("Игры".into(), Rules {
                mode: Mode::Whitelist,
                keys: HashSet::from(["steam.exe".into()]),
            })]),
        };
        let restored: Presets = serde_json::from_slice(&serde_json::to_vec(&presets).unwrap()).unwrap();
        let rules = restored.active_rules().unwrap();
        assert!(!rules.hides("steam.exe", "steam.exe|1"));
        assert!(rules.hides("discord.exe", "discord.exe|0"));
    }
}
