use crate::history::{Detail, Place};
#[cfg(any(test, target_arch = "wasm32"))]
use crate::link::{decode, encode};
use crate::{Backend, Page, Selection};

#[cfg(any(test, target_arch = "wasm32"))]
const PAGES: &[Page] = &[
    Page::Playbooks,
    Page::Runs,
    Page::Triggers,
    Page::Secrets,
    Page::Decisions,
    Page::Approvals,
    Page::Teams,
    Page::Providers,
    Page::Blueprints,
    Page::Clusters,
    Page::Activity,
    Page::Issues,
    Page::Admin,
    Page::Keys,
    Page::Settings,
];

impl Place {
    pub fn page(page: Page) -> Self {
        Self {
            backend: Backend::Controller,
            selection: None,
            page,
            detail: None,
            task: None,
        }
    }

    pub fn selection(selection: Selection) -> Self {
        Self {
            backend: if matches!(selection, Selection::Local(_)) {
                Backend::Local
            } else {
                Backend::Controller
            },
            selection: Some(selection),
            page: Page::Runs,
            detail: None,
            task: None,
        }
    }

    pub fn detail(detail: Detail) -> Self {
        let page = match &detail {
            Detail::Overview(_) => Page::Playbooks,
            Detail::Cluster(_) => Page::Clusters,
            Detail::Decision(_) => Page::Decisions,
            Detail::Secret(_) => Page::Secrets,
            Detail::Team(_) => Page::Teams,
            Detail::Provider(_) => Page::Providers,
            Detail::Webhook(_) => Page::Triggers,
            Detail::Issue(_) => Page::Issues,
        };
        Self {
            detail: Some(detail),
            ..Self::page(page)
        }
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn address(&self) -> String {
        let part = |value: &str| encode(value, b"");
        if self.page == Page::Runs {
            match &self.selection {
                Some(Selection::Live { playbook, launch }) => {
                    let path = format!("#/runs/{}", part(playbook));
                    let path = launch
                        .as_ref()
                        .map_or(path.clone(), |key| format!("{path}/launch/{}", part(key)));
                    return self
                        .task
                        .as_ref()
                        .filter(|_| launch.is_some())
                        .map_or(path.clone(), |task| format!("{path}?task={}", part(task)));
                }
                Some(Selection::Local(pack)) => return format!("#/local/{}", part(pack)),
                None => {}
            }
        }
        let path = format!("#/{}", self.page.id());
        match &self.detail {
            Some(
                Detail::Overview(id)
                | Detail::Cluster(id)
                | Detail::Decision(id)
                | Detail::Secret(id)
                | Detail::Team(id)
                | Detail::Provider(id)
                | Detail::Webhook(id)
                | Detail::Issue(id),
            ) => format!("{path}/{}", part(id)),
            None => path,
        }
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn from_address(address: &str) -> Option<Self> {
        let path = address.strip_prefix("#/")?;
        if path.is_empty() {
            return Some(Self::page(Page::Playbooks));
        }
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let raw = path.split('/').collect::<Vec<_>>();
        let part = |raw: &str| {
            let value = decode(raw)?;
            (!value.is_empty() && value.len() <= 2048 && !value.chars().any(char::is_control))
                .then_some(value)
        };
        let page = PAGES
            .iter()
            .find(|page| raw.first() == Some(&page.id()))
            .copied();
        let task = if query.is_empty() {
            None
        } else {
            Some(part(query.strip_prefix("task=")?)?)
        };
        if task.is_some() && !matches!(raw.as_slice(), ["runs", _, "launch", _]) {
            return None;
        }
        match raw.as_slice() {
            [_] => Some(Self::page(page?)),
            ["runs", id] => Some(Self::selection(Selection::playbook(&part(id)?))),
            ["runs", id, "launch", key] => {
                let (playbook, key) = (part(id)?, part(key)?);
                if !key.starts_with(&format!("playbook:{playbook}:")) {
                    return None;
                }
                Some(Self {
                    task,
                    ..Self::selection(Selection::Live {
                        playbook,
                        launch: Some(key),
                    })
                })
            }
            ["local", pack] => Some(Self::selection(Selection::Local(part(pack)?))),
            [_, id] => {
                let id = part(id)?;
                Some(Self::detail(match page? {
                    Page::Playbooks => Detail::Overview(id),
                    Page::Clusters => Detail::Cluster(id),
                    Page::Decisions => Detail::Decision(id),
                    Page::Secrets => Detail::Secret(id),
                    Page::Teams => Detail::Team(id),
                    Page::Providers => Detail::Provider(id),
                    Page::Triggers => Detail::Webhook(id),
                    Page::Issues => Detail::Issue(id),
                    _ => return None,
                }))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::history::{Detail, Place};
    use crate::{Page, Selection};

    #[test]
    fn view_addresses_round_trip_without_losing_encoded_names_or_launches() {
        let mut places = crate::history::address::PAGES
            .iter()
            .map(|page| Place::page(*page))
            .collect::<Vec<_>>();
        places.extend([
            Place::selection(Selection::playbook("space & unicode λ")),
            Place::selection(Selection::Live {
                playbook: "triage".into(),
                launch: Some("playbook:triage:123".into()),
            }),
            Place::selection(Selection::Local("local pack".into())),
            Place::detail(Detail::Overview("draft:triage".into())),
            Place::detail(Detail::Cluster("default/api-pirate:6443/weaton".into())),
            Place::detail(Detail::Decision("d1".into())),
            Place::detail(Detail::Secret("team/key".into())),
            Place::detail(Detail::Team("team".into())),
            Place::detail(Detail::Provider("provider".into())),
            Place::detail(Detail::Webhook("webhook".into())),
            Place::detail(Detail::Issue("issue".into())),
        ]);
        places.push(Place {
            task: Some("loop/agent & λ".into()),
            ..Place::selection(Selection::Live {
                playbook: "triage".into(),
                launch: Some("playbook:triage:123".into()),
            })
        });
        for place in places {
            assert_eq!(Place::from_address(&place.address()), Some(place));
        }
    }

    #[test]
    fn malformed_or_foreign_addresses_do_not_become_navigation_actions() {
        for address in [
            "https://example.com/#/runs/a",
            "javascript:alert(1)",
            "#/unknown",
            "#/runs/",
            "#/runs/a/launch/playbook:b:1",
            "#/teams/%FF",
            "#/teams/%0A",
            "#/runs/a/extra",
            "#/settings/extra",
            "#/runs/%zz",
            "#/teams/a?task=x",
            "#/runs/a?task=x",
            "#/runs/a/launch/playbook:a:1?task=",
        ] {
            assert!(Place::from_address(address).is_none(), "{address}");
        }
        assert_eq!(
            Place::from_address("#/"),
            Some(Place::page(Page::Playbooks))
        );
    }
}
