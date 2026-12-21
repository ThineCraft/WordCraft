//! What differs when WordCraft ships inside the ThineCraft desktop installer (the cargo feature
//! `thinecraft-bundle`, off by default). The pure functions take the choice as an argument, so
//! both answers are tested in every build; [`BUNDLE`] is the build's own choice.

use std::path::PathBuf;

/// Whether this build is the ThineCraft bundle's WordCraft.
pub const BUNDLE: bool = cfg!(feature = "thinecraft-bundle");

/// Where WordCraft's source and issues live.
pub fn repo_url(bundle: bool) -> &'static str {
    if bundle { "https://github.com/ThineCraft/WordCraft" } else { "https://github.com/storytold/wordcraft" }
}

/// The folder agents use when the person chose none, given the suite's default for WordCraft
/// (`Documents/ArtCraft/Agents/WordCraft`): the bundle's is `Documents/ThineCraft/Agents/WordCraft`.
pub fn default_agent_folder(suite_default: Option<PathBuf>, bundle: bool) -> Option<PathBuf> {
    if !bundle {
        return suite_default;
    }
    // `<documents>/ArtCraft/Agents/<app>`: swap the suite's folder for ThineCraft's.
    let moved = suite_default.as_deref().and_then(|folder| {
        let app = folder.file_name()?;
        let agents = folder.parent()?;
        let suite = agents.parent()?;
        let documents = suite.parent()?;
        (agents.file_name()? == "Agents" && suite.file_name()? == "ArtCraft").then(|| documents.join("ThineCraft").join("Agents").join(app))
    });
    moved.or(suite_default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_bundle_points_at_the_thinecraft_repository() {
        assert_eq!(repo_url(true), "https://github.com/ThineCraft/WordCraft");
        assert_eq!(repo_url(false), "https://github.com/storytold/wordcraft");
    }

    #[test]
    fn the_bundle_keeps_agents_under_thinecraft_in_documents() {
        let suite = Path::new("D:/Documents").join("ArtCraft").join("Agents").join("WordCraft");
        let moved = Path::new("D:/Documents").join("ThineCraft").join("Agents").join("WordCraft");
        assert_eq!(default_agent_folder(Some(suite.clone()), true), Some(moved));
        assert_eq!(default_agent_folder(Some(suite.clone()), false), Some(suite));
        assert_eq!(default_agent_folder(None, true), None);
        // A folder that doesn't have the suite's shape is left as it is.
        assert_eq!(default_agent_folder(Some(PathBuf::from("x")), true), Some(PathBuf::from("x")));
    }
}
