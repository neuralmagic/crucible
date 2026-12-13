use rune::{El, GrowthSpec, Spring, SpringPair, Transition, Tx, col, el, icon};
use rune_theme_opencode::icons as oc;

use crate::ui::Paint;

pub(crate) const FOLD: Spring = Spring::new(0.24, 0.0);
pub(crate) const NAVIGATE: Spring = Spring::new(0.22, 0.0);
pub(crate) const HIGHLIGHT: Spring = Spring::new(0.16, 0.0);

pub(crate) fn hold(tx: &mut Tx, key: &str) {
    tx.motion(FOLD);
    tx.keep_on_screen(key);
}

pub(crate) fn chevron(open: bool, size: f32, p: &Paint) -> El {
    icon(&oc::CHEVRON_RIGHT, size)
        .key("disclosure-chevron")
        .color(p.c.text_faint)
        .rotate(if open {
            std::f32::consts::FRAC_PI_2
        } else {
            0.0
        })
        .motion(FOLD)
        .a11y_hidden()
}

pub(crate) fn fold(key: &str, content: Option<El>) -> El {
    col()
        .key(format!("{key}-fold"))
        .w_full()
        .growth(GrowthSpec::default())
        .child(
            col()
                .key("fold-content")
                .w_full()
                .fold_glide(FOLD)
                .fold_feather(8.0)
                .children(content),
        )
}

pub(crate) fn page(content: El) -> El {
    content.motion(NAVIGATE).transition(
        Transition::offset(8.0, 0.0)
            .combined(Transition::opacity())
            .springs(SpringPair::new(NAVIGATE, Spring::new(0.14, 0.0))),
    )
}

pub(crate) fn navigation_mark(selected: bool, p: &Paint) -> Option<El> {
    selected.then(|| {
        el().key("navigation-mark")
            .absolute(0.0, 7.0)
            .w(3.0)
            .h(14.0)
            .radius(1.5)
            .fill(p.accent)
            .a11y_hidden()
            .matched("main-navigation-mark")
            .matched_motion(NAVIGATE)
    })
}

#[cfg(test)]
mod tests {
    use rune::{Cx, El, Env, Runtime, ScrollSpec, col, el};

    use crate::ui::motion::{fold, hold};

    fn view(open: &bool, _: &mut Cx<bool>) -> El {
        col()
            .w_full()
            .child(el().key("header").h(30.0).w_full())
            .child(fold(
                "test",
                open.then(|| el().key("body").w_full().h(180.0)),
            ))
    }

    fn rect(rt: &Runtime<bool>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing {key}"))
            .rect
    }

    fn toggle(rt: &mut Runtime<bool>, open: bool) {
        rt.update(|state, tx| {
            *state = open;
            tx.animated();
            hold(tx, "header");
        });
    }

    fn settle(rt: &mut Runtime<bool>) {
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn a_disclosure_glides_and_can_reverse_before_it_finishes() {
        let mut rt = Runtime::new(false, view, (400.0, 500.0), Env::new(true, 1.0));
        rt.frame(0.0);
        toggle(&mut rt, true);
        rt.frame(0.0);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        let height = rect(&rt, "fold-content")[3];
        assert!(
            height > 0.0 && height < 180.0,
            "intermediate height: {height}"
        );
        toggle(&mut rt, false);
        settle(&mut rt);
        assert!(rect(&rt, "fold-content")[3] < 0.1);
        assert!(rt.find("body").is_none());
        assert!(!rt.frame(0.1), "closed disclosure must stop drawing");
        toggle(&mut rt, true);
        settle(&mut rt);
        assert!((rect(&rt, "fold-content")[3] - 180.0).abs() < 0.1);
        assert!(!rt.frame(0.1), "open disclosure must stop drawing");
    }

    #[test]
    fn reduced_motion_lands_disclosure_height_without_a_glide() {
        let mut rt = Runtime::new(false, view, (400.0, 500.0), Env::new(true, 1.0));
        rt.set_system_reduced_motion(true);
        rt.frame(0.0);
        toggle(&mut rt, true);
        rt.frame(0.0);
        assert!((rect(&rt, "fold-content")[3] - 180.0).abs() < 0.1);
        toggle(&mut rt, false);
        rt.frame(0.0);
        assert!(rect(&rt, "fold-content")[3] < 0.1);
    }

    #[test]
    fn opening_a_scrolled_disclosure_keeps_its_header_in_place() {
        fn scrolled(open: &bool, cx: &mut Cx<bool>) -> El {
            col()
                .key("viewport")
                .w_full()
                .h_full()
                .scroll(ScrollSpec::default())
                .scroll_anchor()
                .child(el().w_full().h(600.0))
                .child(view(open, cx))
                .child(el().w_full().h(600.0))
        }
        let mut rt = Runtime::new(false, scrolled, (400.0, 400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.update(|_, tx| tx.scroll_center_in_instant("viewport", "header"));
        settle(&mut rt);
        let before = rect(&rt, "header")[1];
        toggle(&mut rt, true);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
            assert!((rect(&rt, "header")[1] - before).abs() < 1.0);
        }
    }
}
