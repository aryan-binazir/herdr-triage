use std::ffi::OsString;
use std::path::PathBuf;

pub struct Paths<F = fn(&str) -> Option<OsString>>(F);

pub const OF_PROCESS: Paths = Paths(|name| std::env::var_os(name));

impl<F: Fn(&str) -> Option<OsString>> Paths<F> {
    /// Not named for the plugin id Herdr passes: the state stays where the README says it is.
    pub fn state_root(&self) -> PathBuf {
        self.dir("HERDR_PLUGIN_STATE_DIR").unwrap_or_else(|| {
            self.dir("XDG_STATE_HOME")
                .filter(|dir| dir.is_absolute())
                .unwrap_or_else(|| self.dir("HOME").unwrap_or_default().join(".local/state"))
                .join("herdr/plugins/ar.triage")
        })
    }

    pub fn socket_path(&self) -> PathBuf {
        self.dir("HERDR_SOCKET_PATH").unwrap_or_else(|| {
            self.herdr_config_home()
                .unwrap_or_default()
                .join("herdr/herdr.sock")
        })
    }

    pub fn plugin_id(&self) -> String {
        (self.0)("HERDR_PLUGIN_ID")
            .and_then(|id| id.into_string().ok())
            .unwrap_or_else(|| "ar.triage".into())
    }

    pub fn plugin_config_dir(&self) -> Option<PathBuf> {
        self.dir("HERDR_PLUGIN_CONFIG_DIR").or_else(|| {
            let plugins = self.herdr_config_home()?.join("herdr/plugins/config");
            Some(plugins.join(self.plugin_id()))
        })
    }

    /// Connected apps are handed this directory, so it has to mean the same from anywhere.
    pub fn mcp_config_home(&self) -> Option<PathBuf> {
        let absolute = |dir: &PathBuf| dir.is_absolute();
        self.dir("XDG_CONFIG_HOME").filter(absolute).or_else(|| {
            self.dir("HOME")
                .filter(absolute)
                .map(|home| home.join(".config"))
        })
    }

    pub fn t3_home(&self) -> Option<PathBuf> {
        let set = |name| (self.0)(name).filter(|value| !value.is_empty());
        set("T3CODE_HOME")
            .map(PathBuf::from)
            .or_else(|| set("HOME").map(|home| PathBuf::from(home).join(".t3")))
    }

    fn herdr_config_home(&self) -> Option<PathBuf> {
        self.dir("XDG_CONFIG_HOME")
            .or_else(|| self.dir("HOME").map(|home| home.join(".config")))
    }

    fn dir(&self, name: &str) -> Option<PathBuf> {
        (self.0)(name).map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use super::Paths;

    fn paths(vars: &[(&str, &str)]) -> Paths<impl Fn(&str) -> Option<OsString> + use<>> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        Paths(move |name: &str| {
            let (_, value) = vars.iter().find(|(var, _)| var == name)?;
            Some(value.clone())
        })
    }

    /// `Path` equality forgives a trailing slash or an interior `./`; the store's name for a socket does not.
    fn spelled(path: &Path) -> &str {
        path.to_str().unwrap_or("not UTF-8")
    }

    #[test]
    fn with_nothing_set_the_socket_and_state_are_relative_and_the_rest_are_unknown() {
        let paths = paths(&[]);

        assert_eq!(spelled(&paths.socket_path()), "herdr/herdr.sock");
        assert_eq!(
            spelled(&paths.state_root()),
            ".local/state/herdr/plugins/ar.triage"
        );
        assert_eq!(paths.plugin_id(), "ar.triage");
        assert_eq!(paths.plugin_config_dir(), None);
        assert_eq!(paths.mcp_config_home(), None);
        assert_eq!(paths.t3_home(), None);
    }

    #[test]
    fn home_alone_places_everything() {
        let paths = paths(&[("HOME", "/home/kit")]);

        assert_eq!(
            spelled(&paths.socket_path()),
            "/home/kit/.config/herdr/herdr.sock"
        );
        assert_eq!(
            spelled(&paths.state_root()),
            "/home/kit/.local/state/herdr/plugins/ar.triage"
        );
        assert_eq!(
            paths.plugin_config_dir(),
            Some(PathBuf::from(
                "/home/kit/.config/herdr/plugins/config/ar.triage"
            ))
        );
        assert_eq!(
            paths.mcp_config_home(),
            Some(PathBuf::from("/home/kit/.config"))
        );
        assert_eq!(paths.t3_home(), Some(PathBuf::from("/home/kit/.t3")));
    }

    #[test]
    fn the_variables_herdr_sets_win_as_given_even_empty_or_relative() {
        let home = ("HOME", "/home/kit");
        let xdg = ("XDG_CONFIG_HOME", "/xdg");
        let state = ("XDG_STATE_HOME", "/state");

        for given in ["/run/herdr.sock", "./herdr.sock", ""] {
            let paths = paths(&[home, xdg, ("HERDR_SOCKET_PATH", given)]);
            assert_eq!(spelled(&paths.socket_path()), given);
        }
        for given in ["/plugin/state", "plugin/state", ""] {
            let paths = paths(&[home, state, ("HERDR_PLUGIN_STATE_DIR", given)]);
            assert_eq!(spelled(&paths.state_root()), given);
        }
        for given in ["/plugin/config", "plugin/config", ""] {
            let paths = paths(&[home, xdg, ("HERDR_PLUGIN_CONFIG_DIR", given)]);
            assert_eq!(
                paths.plugin_config_dir().as_deref().map(spelled),
                Some(given)
            );
        }
    }

    #[test]
    fn herdrs_socket_and_plugin_settings_follow_a_config_home_that_is_relative_or_empty() {
        let relative = paths(&[("HOME", "/home/kit"), ("XDG_CONFIG_HOME", "xdg")]);
        assert_eq!(spelled(&relative.socket_path()), "xdg/herdr/herdr.sock");
        assert_eq!(
            relative.plugin_config_dir(),
            Some(PathBuf::from("xdg/herdr/plugins/config/ar.triage"))
        );

        let empty = paths(&[("HOME", "/home/kit"), ("XDG_CONFIG_HOME", "")]);
        assert_eq!(spelled(&empty.socket_path()), "herdr/herdr.sock");
        assert_eq!(
            empty.plugin_config_dir(),
            Some(PathBuf::from("herdr/plugins/config/ar.triage"))
        );

        let absolute = paths(&[("HOME", "/home/kit"), ("XDG_CONFIG_HOME", "/xdg")]);
        assert_eq!(spelled(&absolute.socket_path()), "/xdg/herdr/herdr.sock");
        assert_eq!(
            absolute.plugin_config_dir(),
            Some(PathBuf::from("/xdg/herdr/plugins/config/ar.triage"))
        );

        let relative_home = paths(&[("HOME", "kit")]);
        assert_eq!(
            spelled(&relative_home.socket_path()),
            "kit/.config/herdr/herdr.sock"
        );
        assert_eq!(
            relative_home.plugin_config_dir(),
            Some(PathBuf::from("kit/.config/herdr/plugins/config/ar.triage"))
        );

        let empty_home = paths(&[("HOME", "")]);
        assert_eq!(
            spelled(&empty_home.socket_path()),
            ".config/herdr/herdr.sock"
        );
        assert_eq!(
            empty_home.plugin_config_dir(),
            Some(PathBuf::from(".config/herdr/plugins/config/ar.triage"))
        );
    }

    #[test]
    fn the_mcp_config_home_passes_over_anything_not_absolute() {
        let absolute = paths(&[("HOME", "/home/kit"), ("XDG_CONFIG_HOME", "/xdg")]);
        assert_eq!(absolute.mcp_config_home(), Some(PathBuf::from("/xdg")));

        for ignored in ["xdg", ""] {
            let paths = paths(&[("HOME", "/home/kit"), ("XDG_CONFIG_HOME", ignored)]);
            assert_eq!(
                paths.mcp_config_home(),
                Some(PathBuf::from("/home/kit/.config"))
            );
        }
        for home in ["kit", ""] {
            assert_eq!(paths(&[("HOME", home)]).mcp_config_home(), None);
        }
    }

    #[test]
    fn state_passes_over_a_state_home_that_is_not_absolute_but_takes_any_home() {
        let absolute = paths(&[("HOME", "/home/kit"), ("XDG_STATE_HOME", "/state")]);
        assert_eq!(
            spelled(&absolute.state_root()),
            "/state/herdr/plugins/ar.triage"
        );

        for ignored in ["state", ""] {
            let paths = paths(&[("HOME", "kit"), ("XDG_STATE_HOME", ignored)]);
            assert_eq!(
                spelled(&paths.state_root()),
                "kit/.local/state/herdr/plugins/ar.triage"
            );
        }

        assert_eq!(
            spelled(&paths(&[("HOME", "")]).state_root()),
            ".local/state/herdr/plugins/ar.triage"
        );
    }

    #[test]
    fn the_plugin_id_names_the_plugins_settings_but_not_its_state() {
        let renamed = paths(&[("HOME", "/home/kit"), ("HERDR_PLUGIN_ID", "kit.fork")]);
        assert_eq!(renamed.plugin_id(), "kit.fork");
        assert_eq!(
            renamed.plugin_config_dir(),
            Some(PathBuf::from(
                "/home/kit/.config/herdr/plugins/config/kit.fork"
            ))
        );
        assert_eq!(
            spelled(&renamed.state_root()),
            "/home/kit/.local/state/herdr/plugins/ar.triage"
        );

        let empty = paths(&[("HOME", "/home/kit"), ("HERDR_PLUGIN_ID", "")]);
        assert_eq!(empty.plugin_id(), "");
        assert_eq!(
            empty.plugin_config_dir().as_deref().map(spelled),
            Some("/home/kit/.config/herdr/plugins/config/")
        );
    }

    #[test]
    fn a_plugin_id_that_is_not_text_is_dropped_while_a_path_keeps_its_bytes() {
        let odd = OsStr::from_bytes(b"/odd\xff");
        let paths = Paths(|_: &str| Some(odd.to_owned()));

        assert_eq!(paths.plugin_id(), "ar.triage");
        assert_eq!(paths.socket_path().as_os_str(), odd);
        assert_eq!(paths.state_root().as_os_str(), odd);
        assert_eq!(paths.t3_home().as_deref().map(Path::as_os_str), Some(odd));
    }

    #[test]
    fn t3_passes_over_empty_values_and_takes_relative_ones() {
        let empty = paths(&[("HOME", "/home/kit"), ("T3CODE_HOME", "")]);
        assert_eq!(empty.t3_home(), Some(PathBuf::from("/home/kit/.t3")));

        let relative = paths(&[("HOME", "/home/kit"), ("T3CODE_HOME", "t3")]);
        assert_eq!(relative.t3_home(), Some(PathBuf::from("t3")));

        assert_eq!(
            paths(&[("HOME", "kit")]).t3_home(),
            Some(PathBuf::from("kit/.t3"))
        );
        assert_eq!(paths(&[("HOME", "")]).t3_home(), None);
    }
}
