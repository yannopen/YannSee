//! Persistent settings: `config.toml` in `%APPDATA%\\YannSee` (see `platform::user_data_dir`);
//! read from next to the executable when only an old copy exists there.
//!
//! Deliberately minimal format (one key per line), read without a dependency:
//! ```toml
//! max_ram_mb = 2048
//! select_in_explorer = true
//! windowed = false
//! fit = "page"
//! ```

pub const DEFAULT_MAX_RAM_MB: u32 = 2048;
pub const MIN_RAM_MB: u32 = 256;
pub const MAX_RAM_MB: u32 = 65536;

/// What "Fit" adjusts the image to: the whole page, its width or its height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FitMode {
    #[default]
    Page,
    Width,
    Height,
}

impl FitMode {
    fn name(self) -> &'static str {
        match self {
            FitMode::Page => "page",
            FitMode::Width => "width",
            FitMode::Height => "height",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Total budget of the decoded image cache (half screen versions, half full resolution).
    pub max_ram_mb: u32,
    /// On exit, select the last image viewed in Windows Explorer.
    pub select_in_explorer: bool,
    /// Windowed mode instead of borderless full screen (last mode chosen, kept between launches).
    pub windowed: bool,
    /// Fit mode chosen in the right-click menu (kept between launches).
    pub fit: FitMode,
}

impl Default for Config {
    fn default() -> Self {
        Self { max_ram_mb: DEFAULT_MAX_RAM_MB, select_in_explorer: true, windowed: false, fit: FitMode::Page }
    }
}

impl Config {
    pub const FILE: &str = "config.toml";

    /// Reads `config.toml`; defaults if missing or invalid.
    pub fn load() -> Self {
        Self::parse(&crate::platform::read_user_file(Self::FILE).unwrap_or_default())
    }

    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim().trim_matches('"');
            match key.trim() {
                "max_ram_mb" => {
                    if let Ok(v) = value.parse::<u32>() {
                        cfg.max_ram_mb = v.clamp(MIN_RAM_MB, MAX_RAM_MB);
                    }
                }
                "select_in_explorer" => {
                    if let Ok(v) = value.parse::<bool>() {
                        cfg.select_in_explorer = v;
                    }
                }
                "windowed" => {
                    if let Ok(v) = value.parse::<bool>() {
                        cfg.windowed = v;
                    }
                }
                "fit" => {
                    cfg.fit = match value {
                        "width" => FitMode::Width,
                        "height" => FitMode::Height,
                        _ => FitMode::Page,
                    }
                }
                _ => {}
            }
        }
        cfg
    }

    pub fn to_toml(self) -> String {
        format!(
            "# YannSee — réglages\n\
             # Budget RAM total du cache d'images, en Mo\n\
             # (moitié pour les versions écran, moitié pour la pleine définition).\n\
             max_ram_mb = {}\n\
             # À la fermeture, sélectionner la dernière image vue dans l'Explorateur.\n\
             select_in_explorer = {}\n\
             # Mode fenêtré (false = plein écran) : dernier mode choisi.\n\
             windowed = {}\n\
             # Ajustement : \"page\" (image entière), \"width\" (largeur), \"height\" (hauteur).\n\
             fit = \"{}\"\n",
            self.max_ram_mb,
            self.select_in_explorer,
            self.windowed,
            self.fit.name()
        )
    }

    pub fn save(self) -> std::io::Result<()> {
        crate::platform::write_user_file(Self::FILE, &self.to_toml()).map(|_| ())
    }

    /// Budgets (screen versions, full resolution) in bytes.
    pub fn budgets(self) -> (usize, usize) {
        let total = self.max_ram_mb as usize * 1024 * 1024;
        (total / 2, total - total / 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_roundtrip() {
        assert_eq!(Config::parse("").max_ram_mb, 2048);
        assert!(Config::parse("").select_in_explorer);
        assert_eq!(Config::parse("max_ram_mb = 4096 # commentaire").max_ram_mb, 4096);
        assert_eq!(Config::parse("max_ram_mb = 1").max_ram_mb, MIN_RAM_MB);
        assert_eq!(Config::parse("max_ram_mb = abc").max_ram_mb, 2048);
        assert!(!Config::parse("select_in_explorer = false").select_in_explorer);
        assert!(!Config::parse("").windowed);
        assert!(Config::parse("windowed = true").windowed);
        assert_eq!(Config::parse("").fit, FitMode::Page);
        assert_eq!(Config::parse("fit = \"width\"").fit, FitMode::Width);
        let c = Config { max_ram_mb: 3072, select_in_explorer: false, windowed: true, fit: FitMode::Height };
        assert_eq!(Config::parse(&c.to_toml()), c);
        assert_eq!(Config::default().budgets(), (1 << 30, 1 << 30));
    }
}
