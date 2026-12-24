//! A notification opened in the app: what its link leads to.

/// What a notification is about, from its viewer path.
#[derive(Clone, Debug, PartialEq)]
pub enum About {
    /// A moment on a camera.
    Replay {
        camera: String,
        t_ms: f64,
    },
    Garage,
    Spend,
    /// Nothing more to show than the text itself.
    Nothing,
}

fn param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let (_, q) = url.split_once('?')?;
    q.split('&').find_map(|p| {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        (k == name).then_some(v)
    })
}

/// Reads a path like `/?t=1700000000000&camera=door`.
pub fn about(url: &str) -> About {
    if let (Some(t), Some(camera)) = (
        param(url, "t").and_then(|t| t.parse().ok()),
        param(url, "camera").filter(|c| !c.is_empty()),
    ) {
        return About::Replay {
            camera: camera.into(),
            t_ms: t,
        };
    }
    if param(url, "garage").is_some() {
        About::Garage
    } else if param(url, "spend").is_some() {
        About::Spend
    } else {
        About::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_say_what_they_are_about() {
        assert_eq!(
            about("/?t=1700000000000&camera=door&greeter=1"),
            About::Replay {
                camera: "door".into(),
                t_ms: 1_700_000_000_000.0
            }
        );
        assert_eq!(about("/?garage=1"), About::Garage);
        assert_eq!(about("/?spend=1"), About::Spend);
        assert_eq!(about("/?brief=1"), About::Nothing);
        assert_eq!(about("/?today"), About::Nothing);
        assert_eq!(about("/"), About::Nothing);
        assert_eq!(about("/?t=5"), About::Nothing);
    }
}
