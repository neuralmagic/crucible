//! The Evangelion theme's graphics, ported from Evangelion UI (MIT, <https://www.ff.bio/ui/evangelion>)
//! as vector shapes: the hex field monitor, caution bands, emergency tile, segment clock and level
//! bars. They hold still, so a window at rest draws nothing.

use crate::model::Verdict;
use crate::ui::skin::evangelion::CONDENSED;
use crate::ui::{Paint, theme};
use rune::tok::Family;
use rune::{Color, El, LineCap, Shape, TextStyle, canvas, col, el, row, text};

const FIELD: [f32; 2] = [447.0, 300.0];
const BAND_SPAN: f32 = 3200.0;
const HEX_RATIO: f32 = 0.866_025_4;
const MINCHO: Family =
    Family::Named("Shippori Mincho B1, Hiragino Mincho ProN, Noto Serif CJK JP, Yu Mincho");

const AMBER: &str = "#f08724";
const VOID: &str = "#060405";
const VERMILION: &str = "#ff3b30";

/// What the hex field shows: a held cluster, or a body that has broken through.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Operation,
    Breach,
}

impl Field {
    fn heat(self, x: f32, y: f32) -> f32 {
        let lobe = |cx: f32, cy: f32, sx: f32, sy: f32, r: f32| {
            1.0 - ((x - cx) * sx).hypot((y - cy) * sy) / r
        };
        match self {
            Field::Operation => lobe(0.5, 0.3, 1.05, 0.8, 0.128),
            Field::Breach => {
                let s = 1.09;
                let warp = 0.032 * (x * 14.0).sin() * (y * 12.0).cos();
                [
                    lobe(0.43, 0.48, 1.15, 0.92, 0.29 * s) - warp,
                    lobe(0.37, 0.30, 1.35, 1.15, 0.22 * s) - warp,
                    lobe(0.55, 0.56, 1.15, 1.2, 0.22 * s) - warp,
                    lobe(0.77, 0.73, 1.25, 1.25, 0.125 * s) * 0.94,
                    lobe(0.16, 0.36, 1.5, 1.1, 0.12 * s) * 0.38,
                ]
                .into_iter()
                .fold(0.0, f32::max)
            }
        }
    }

    pub(crate) fn ink(self, heat: f32) -> Option<Color> {
        let (steps, inks) = match self {
            Field::Operation => (
                [0.68, 0.36],
                [("#f4662a", 0.94), ("#ba3a1e", 0.72), ("#601c12", 0.44)],
            ),
            Field::Breach => (
                [0.52, 0.28],
                [("#f2322c", 0.95), ("#a41e1a", 0.76), ("#4c1111", 0.5)],
            ),
        };
        let (code, alpha) = match heat {
            h if h <= 0.08 => return None,
            h if h > steps[0] => inks[0],
            h if h > steps[1] => inks[1],
            _ => inks[2],
        };
        Some(theme::hex(code).alpha(alpha))
    }
}

fn mix(stops: &[(f32, &str)], at: f32) -> Color {
    let next = stops
        .iter()
        .position(|(stop, _)| *stop >= at)
        .unwrap_or(stops.len() - 1);
    let (from, to) = (stops[next.saturating_sub(1)], stops[next]);
    let t = ((at - from.0) / (to.0 - from.0).max(f32::EPSILON)).clamp(0.0, 1.0);
    let (a, b) = (theme::hex(from.1), theme::hex(to.1));
    let lerp = |a: f32, b: f32| a + (b - a) * t;
    Color {
        r: lerp(a.r, b.r),
        g: lerp(a.g, b.g),
        b: lerp(a.b, b.b),
        a: 1.0,
    }
}

pub(crate) fn pointy(x: f32, y: f32, r: f32) -> [[f32; 2]; 6] {
    std::array::from_fn(|i| {
        let (sin, cos) =
            (i as f32 * std::f32::consts::FRAC_PI_3 - std::f32::consts::FRAC_PI_2).sin_cos();
        [x + r * cos, y + r * sin]
    })
}

fn hex_radius(w: f32) -> f32 {
    w / (w / 20.0).round().max(1.0) / 3f32.sqrt()
}

fn cells([w, h]: [f32; 2]) -> Vec<[f32; 2]> {
    let r = hex_radius(w);
    let (dx, dy) = (r * 3f32.sqrt(), r * 1.5);
    (-1..=(h / dy).ceil() as i32 + 1)
        .flat_map(|line| {
            let shift = if line % 2 == 0 { 0.0 } else { dx / 2.0 };
            (-1..=(w / dx).ceil() as i32 + 1)
                .map(move |at| [at as f32 * dx + shift, line as f32 * dy + r * 0.4])
        })
        .collect()
}

fn lattice([w, h]: [f32; 2], field: Option<Field>) -> Shape {
    let r = hex_radius(w);
    let cells = cells([w, h]);

    let mut shape = Shape::new();
    for [x, y] in &cells {
        if let Some(ink) = field.and_then(|field| field.ink(field.heat(x / w, y / h))) {
            shape = shape.fill(pointy(*x, *y, r * 0.92).to_vec(), ink);
        }
    }
    let wire = [
        (0.0, "#2f3ac2"),
        (0.32, "#1f6192"),
        (0.68, "#1e8e62"),
        (1.0, "#2ac448"),
    ];
    for [x, y] in &cells {
        let corners = pointy(*x, *y, r);
        shape = shape.stroke_with(
            corners[..4].to_vec(),
            false,
            1.05,
            LineCap::Butt,
            mix(&wire, (y / h).clamp(0.0, 1.0)).alpha(0.6),
        );
    }
    let (left, right) = (w * 0.026, w * 0.974);
    let mut y = 6.0;
    let mut tick = 0;
    while y < h - 4.0 {
        let len = if tick % 5 == 0 { 9.0 } else { 4.5 };
        let ink = mix(&wire, y / h);
        shape = shape
            .line([left, y], [left + len, y], 1.5, LineCap::Butt, ink)
            .line([right, y], [right - len, y], 1.5, LineCap::Butt, ink);
        y += 9.0;
        tick += 1;
    }
    shape
}

fn stripes(width: f32, height: f32) -> Shape {
    let pitch = (height * 0.9).max(9.0);
    let lean = height * 0.53;
    let ink = theme::hex("#eaa626");
    (-1..=(width / pitch).ceil() as i32).fold(Shape::new(), |shape, n| {
        let x = n as f32 * pitch;
        let wide = pitch * 0.52;
        shape.fill(
            vec![
                [x, height],
                [x + wide, height],
                [x + wide + lean, 0.0],
                [x + lean, 0.0],
            ],
            ink,
        )
    })
}

pub(crate) fn band(key: &str, height: f32) -> El {
    el().key(key.to_string())
        .w_full()
        .h(height)
        .min_w(0.0)
        .fill(theme::hex("#47190d"))
        .clip_rounded(0.0)
        .child(
            canvas(stripes(BAND_SPAN, height))
                .size(BAND_SPAN, height)
                .absolute(0.0, 0.0),
        )
}

pub(crate) fn kanji(word: &str, size: f32, ink: Color, p: &Paint) -> Option<El> {
    (!cfg!(target_arch = "wasm32")).then(|| {
        text(word.to_string())
            .font(p.sized(TextStyle::new(size, 700.0).family(MINCHO)))
            .color(ink)
    })
}

pub(crate) fn verdict_kanji(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::NotRun => "待機",
        Verdict::Running => "作戦中",
        Verdict::Unfinished => "未了",
        Verdict::Valid => "可決",
        Verdict::Invalid => "否決",
        Verdict::Error => "異常",
        Verdict::Cancelled => "中止",
    }
}

pub(crate) fn stat_kanji(key: &str) -> Option<&'static str> {
    Some(match key {
        "status" => "状態",
        "spend" => "消費",
        "tasks" => "作業",
        "agents" => "操作",
        "time" => "活動時間",
        _ => return None,
    })
}

/// A run in the field: its place along the time axis, how it went and what stands for it.
pub(crate) struct Run<'a> {
    pub at: f32,
    pub verdict: Verdict,
    pub press: Box<dyn FnOnce(El) -> El + 'a>,
}

pub(crate) const RULER: f32 = 34.0;

fn seats(at: &[f32], size: [f32; 2]) -> Vec<Option<[f32; 2]>> {
    let [w, h] = size;
    let r = hex_radius(w);
    let mut free: Vec<[f32; 2]> = cells(size)
        .into_iter()
        .filter(|[x, y]| (RULER..=w - RULER).contains(x) && (r..=h - r).contains(y))
        .collect();
    at.iter()
        .map(|at| {
            let x = RULER + at * (w - 2.0 * RULER);
            let away = |cell: &[f32; 2]| ((cell[0] - x) * 1.6).hypot(cell[1] - h / 2.0);
            let nearest =
                (0..free.len()).min_by(|a, b| away(&free[*a]).total_cmp(&away(&free[*b])))?;
            Some(free.swap_remove(nearest))
        })
        .collect()
}

pub(crate) fn history(runs: Vec<Run<'_>>, p: &Paint) -> El {
    const KEY: &str = "runs-field";
    let w = rune::memo::layout_size(KEY).map_or(900.0, |[w, _]| w.max(200.0));
    let rows = (runs.len() as f32 * 1.7 * 20.0 / (w - 2.0 * RULER))
        .ceil()
        .clamp(7.0, 24.0);
    let size = [w, rows * hex_radius(w) * 1.5];
    let r = hex_radius(w);
    let seated = seats(&runs.iter().map(|run| run.at).collect::<Vec<_>>(), size);
    let breached: Vec<[f32; 2]> = runs
        .iter()
        .zip(&seated)
        .filter(|(run, _)| run.verdict.is_bad())
        .filter_map(|(_, seat)| *seat)
        .collect();
    let halo = cells(size).into_iter().fold(Shape::new(), |shape, [x, y]| {
        let near = breached
            .iter()
            .map(|[bx, by]| (x - bx).hypot(y - by) / (r * 3f32.sqrt()))
            .fold(f32::MAX, f32::min);
        let alpha = match near {
            near if near < 1.1 => 0.62,
            near if near < 2.1 => 0.28,
            _ => return shape,
        };
        shape.fill(
            pointy(x, y, r * 0.92).to_vec(),
            theme::hex("#a41e1a").alpha(alpha),
        )
    });
    let [w, h] = size;
    let mut stage = el()
        .key("runs-cells")
        .w_full()
        .h(h)
        .gradient(theme::hex("#08051a"), theme::hex("#051408"))
        .clip_rounded(0.0)
        .child(canvas(halo).size(w, h).absolute(0.0, 0.0))
        .child(canvas(lattice(size, None)).size(w, h).absolute(0.0, 0.0));
    for (run, seat) in runs.into_iter().zip(seated) {
        let Some([x, y]) = seat else { continue };
        let ink = match run.verdict {
            Verdict::Valid => theme::hex("#55f0b1"),
            Verdict::Invalid | Verdict::Error => theme::hex("#ff3b30"),
            Verdict::Running => theme::hex("#ff9d4c"),
            Verdict::Cancelled | Verdict::NotRun | Verdict::Unfinished => p.c.text_faint,
        };
        let cell = canvas(Shape::new().fill(pointy(r, r, r * 0.86).to_vec(), ink))
            .size(2.0 * r, 2.0 * r)
            .absolute(x - r, y - r);
        stage = stage.child((run.press)(cell));
    }
    col()
        .key(KEY)
        .w_full()
        .shadow(0.0, 12.0, theme::hex(AMBER).alpha(0.3))
        .child(band("runs-field-top", 14.0))
        .child(stage)
        .child(band("runs-field-bottom", 14.0))
}

pub(crate) fn monitor(title: &str, line: &str, field: Field, p: &Paint) -> El {
    let amber = theme::hex(AMBER);
    let [w, h] = FIELD;
    let plate = col()
        .w(320.0)
        .padding(4.0)
        .radius(10.0)
        .fill(theme::hex("#0e0603").alpha(0.8))
        .border(2.0, amber)
        .shadow(0.0, 14.0, amber.alpha(0.45))
        .child(
            col()
                .w_full()
                .px(12.0)
                .py(8.0)
                .gap(5.0)
                .radius(6.0)
                .border(2.0, amber)
                .child(
                    text(title.to_uppercase())
                        .font(p.display(TextStyle::new(22.0, 700.0).lh(24.0)))
                        .color(theme::hex("#ff9d4c"))
                        .wrap(),
                )
                .child(el().w_full().h(2.0).fill(amber))
                .child(
                    text(line.to_string())
                        .font(p.k.ty.ui)
                        .color(theme::hex("#f49058"))
                        .wrap(),
                ),
        );
    col()
        .key("hex-field")
        .w(w)
        .shrink()
        .min_w(0.0)
        .border(1.5, theme::hex("#e06a26"))
        .shadow(0.0, 12.0, amber.alpha(0.42))
        .child(band("hex-field-top", 24.0))
        .child(
            col()
                .w_full()
                .h(h)
                .items_center()
                .justify_end()
                .pb(26.0)
                .gradient(theme::hex("#08051a"), theme::hex("#051408"))
                .clip_rounded(0.0)
                .child(
                    canvas(lattice(FIELD, Some(field)))
                        .size(w, h)
                        .absolute(0.0, 0.0),
                )
                .child(plate),
        )
        .child(band("hex-field-bottom", 20.0))
}

pub(crate) fn emergency(size: f32) -> El {
    let (w, h) = (size, size * HEX_RATIO);
    let at = |x: f32, y: f32| [x * w, y * h];
    let ink = theme::hex("#1a0504");
    let tile = Shape::new()
        .fill(
            vec![
                at(0.25, 0.0),
                at(0.75, 0.0),
                at(1.0, 0.5),
                at(0.75, 1.0),
                at(0.25, 1.0),
                at(0.0, 0.5),
            ],
            theme::hex(VERMILION),
        )
        .fill(vec![at(0.5, 0.1), at(0.65, 0.38), at(0.35, 0.38)], ink)
        .fill(vec![at(0.35, 0.62), at(0.65, 0.62), at(0.5, 0.9)], ink);
    el().size(w, h)
        .center()
        .child(canvas(tile).size(w, h).absolute(0.0, 0.0))
        .child(
            text("EMERGENCY")
                .font(
                    TextStyle::new(size * 0.15, 800.0)
                        .lh(size * 0.18)
                        .family(Family::Named(CONDENSED)),
                )
                .color(ink),
        )
}

pub(crate) fn alarm(content: El) -> El {
    col()
        .key("banner")
        .w_full()
        .fill(theme::hex("#1c0503"))
        .border(1.5, theme::hex(VERMILION))
        .child(band("banner-top", 10.0))
        .child(
            row()
                .w_full()
                .px(14.0)
                .py(10.0)
                .gap(14.0)
                .center_y()
                .child(emergency(84.0))
                .child(content),
        )
        .child(band("banner-bottom", 10.0))
}

pub(crate) fn status_plate(verdict: Verdict, ink: Color, p: &Paint) -> El {
    let solid = !matches!(verdict, Verdict::NotRun | Verdict::Unfinished);
    let on = if solid { theme::hex(VOID) } else { ink };
    let plate = row()
        .role("status")
        .label(verdict.label())
        .px(8.0)
        .h(22.0 * p.k.text_scale())
        .gap(6.0)
        .center_y()
        .border(1.5, ink)
        .child(
            text(verdict.label().to_uppercase())
                .font(p.display(TextStyle::new(14.0, 700.0).lh(18.0)))
                .color(on),
        )
        .children(kanji(verdict_kanji(verdict), 13.0, on, p));
    if solid { plate.fill(ink) } else { plate }
}

const SEGMENTS: [u8; 10] = [
    0b0111111, 0b0000110, 0b1011011, 0b1001111, 0b1100110, 0b1101101, 0b1111101, 0b0000111,
    0b1111111, 0b1101111,
];

fn digit(value: u8, height: f32, lit: Color) -> El {
    let (w, h, t) = (height * 0.56, height, height * 0.13);
    let (m, g) = (h / 2.0, height * 0.02);
    let across = |y: f32| {
        let (a, b) = (t / 2.0 + g, w - t / 2.0 - g);
        let half = t / 2.0;
        vec![
            [a, y],
            [a + half, y - half],
            [b - half, y - half],
            [b, y],
            [b - half, y + half],
            [a + half, y + half],
        ]
    };
    let down = |x: f32, top: f32, bottom: f32| {
        let (a, b, half) = (top + g, bottom - g, t / 2.0);
        vec![
            [x, a],
            [x + half, a + half],
            [x + half, b - half],
            [x, b],
            [x - half, b - half],
            [x - half, a + half],
        ]
    };
    let (l, r, top, bottom) = (t / 2.0, w - t / 2.0, t / 2.0, h - t / 2.0);
    let shape = [
        across(top),
        down(r, top, m),
        down(r, m, bottom),
        across(bottom),
        down(l, m, bottom),
        down(l, top, m),
        across(m),
    ]
    .into_iter()
    .enumerate()
    .fold(Shape::new(), |shape, (n, points)| {
        let on = SEGMENTS[usize::from(value)] >> n & 1 == 1;
        shape.fill(points, if on { lit } else { lit.alpha(0.1) })
    });
    canvas(shape).size(w, h)
}

pub(crate) fn clock(time: &str, p: &Paint) -> Option<El> {
    let shown = time.strip_prefix("at ").unwrap_or(time);
    if !shown.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let lit = theme::hex(VERMILION);
    let height = 20.0 * p.k.text_scale();
    Some(
        row()
            .role("text")
            .label(time.to_string())
            .gap(2.5)
            .items_end()
            .children(shown.chars().map(|c| {
                match c.to_digit(10) {
                    Some(value) => digit(value as u8, height, lit),
                    None => text(c.to_string())
                        .font(p.display(TextStyle::new(12.0, 700.0).lh(13.0)))
                        .color(lit),
                }
            })),
    )
}

pub(crate) fn level_bars(key: &str, parts: &[(f32, Color)], p: &Paint) -> El {
    const BLOCKS: usize = 24;
    let shape = (0..BLOCKS).fold(Shape::new().view_box(240.0, 8.0), |shape, n| {
        let middle = (n as f32 + 0.5) / BLOCKS as f32;
        let x = n as f32 * 10.0;
        shape.fill(
            vec![[x, 8.0], [x + 6.0, 8.0], [x + 9.0, 0.0], [x + 3.0, 0.0]],
            level(parts, middle).unwrap_or(p.c.layer_03),
        )
    });
    canvas(shape).key(key.to_string()).grow(1.0).h(8.0)
}

fn level(parts: &[(f32, Color)], at: f32) -> Option<Color> {
    let mut reach = 0.0;
    parts.iter().find_map(|(fraction, ink)| {
        reach += fraction.max(0.0);
        (at <= reach).then_some(*ink)
    })
}

#[cfg(test)]
mod tests {
    use crate::ui::skin::evangelion::art::*;

    #[test]
    fn every_digit_lights_the_segments_a_seven_segment_display_does() {
        assert_eq!(
            SEGMENTS.map(|lit| lit.count_ones()),
            [6, 2, 5, 5, 4, 5, 6, 3, 7, 6]
        );
    }

    #[test]
    fn a_held_field_is_cold_at_its_edges_and_a_breach_covers_more_of_it() {
        let hot = |field: Field| {
            (0..400)
                .filter(|n| {
                    let (x, y) = ((n % 20) as f32 / 20.0, (n / 20) as f32 / 20.0);
                    field.ink(field.heat(x, y)).is_some()
                })
                .count()
        };
        assert!(
            Field::Operation
                .ink(Field::Operation.heat(0.5, 0.3))
                .is_some()
        );
        assert!(
            Field::Operation
                .ink(Field::Operation.heat(0.0, 0.0))
                .is_none()
        );
        assert!(hot(Field::Operation) > 0);
        assert!(hot(Field::Breach) > 3 * hot(Field::Operation));
    }

    #[test]
    fn every_run_gets_its_own_cell_near_its_time() {
        let at: Vec<f32> = (0..120).map(|n| n as f32 / 119.0).collect();
        let seats = seats(&at, [900.0, 160.0]);
        let mut taken = std::collections::HashSet::new();
        for (at, seat) in at.iter().zip(&seats) {
            let [x, y] = seat.expect("a free cell");
            assert!(taken.insert((x.to_bits(), y.to_bits())));
            assert!((x - (RULER + at * (900.0 - 2.0 * RULER))).abs() < 60.0);
        }
        assert!(crowded().iter().any(Option::is_none));
    }

    fn crowded() -> Vec<Option<[f32; 2]>> {
        seats(&[0.5; 50], [100.0, 40.0])
    }

    #[test]
    fn level_bars_fill_in_order_and_leave_the_rest_unlit() {
        let parts = [
            (0.25, Color::WHITE),
            (0.0, Color::WHITE),
            (0.25, Color::BLACK),
        ];
        assert_eq!(level(&parts, 0.1), Some(Color::WHITE));
        assert_eq!(level(&parts, 0.4), Some(Color::BLACK));
        assert_eq!(level(&parts, 0.6), None);
    }
}
