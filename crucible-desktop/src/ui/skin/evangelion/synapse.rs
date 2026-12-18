//! The Evangelion theme's task graph: every task is a synapse connector slab, and a hex field
//! under them reads the run. Cells near a failed task are breached, cells near a running one
//! glow, and the mesh fades out with distance from the tasks.

use crate::session::{TaskState, TaskView};
use crate::ui::graph_source::graph_node;
use crate::ui::skin::evangelion::art::{Field, pointy};
use crate::ui::{Paint, theme};
use crucible_contract::session::TaskStatus;
use rune::{Color, El, LineCap, Shape, canvas, el};

const REACH: f32 = 120.0;
const BREACH: f32 = 72.0;
const GLOW: f32 = 52.0;
const GAP: f32 = 5.0;
const CELL: f32 = 20.0;
const MOST_CELLS: f32 = 1600.0;

/// How far a task has got, as its connector shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seat {
    Open,
    Live,
    Seated,
    Severed,
    Bypassed,
}

impl Seat {
    fn of(state: TaskState) -> Seat {
        match state {
            TaskState::Pending => Seat::Open,
            TaskState::Running(_) => Seat::Live,
            TaskState::Settled(status) if status.passed() => Seat::Seated,
            TaskState::Settled(TaskStatus::Skipped | TaskStatus::NotTaken) => Seat::Bypassed,
            TaskState::Settled(_) => Seat::Severed,
        }
    }

    fn slab(self, p: &Paint) -> Color {
        match self {
            Seat::Open => theme::hex("#8d7865"),
            Seat::Live => p.accent,
            Seat::Seated => theme::hex("#55f0b1"),
            Seat::Severed => theme::hex("#e5281d"),
            Seat::Bypassed => theme::hex("#6b5a4b"),
        }
    }

    fn wire(self) -> Color {
        theme::hex(match self {
            Seat::Open | Seat::Bypassed => "#2f3ac2",
            Seat::Live => "#f08724",
            Seat::Seated => "#1e8e62",
            Seat::Severed => "#c8150c",
        })
    }
}

/// A task's box in the drawing, which way its slab climbs, and its state.
struct Connector {
    rect: [f32; 4],
    climbs: bool,
    seat: Seat,
}

impl Connector {
    fn distance(&self, [x, y]: [f32; 2]) -> f32 {
        let [left, top, w, h] = self.rect;
        let dx = (left - x).max(x - left - w).max(0.0);
        let dy = (top - y).max(y - top - h).max(0.0);
        dx.hypot(dy)
    }
}

fn connectors<'a>(
    tasks: &[TaskView],
    places: impl Iterator<Item = (&'a str, [f32; 4])>,
    [across, down]: [f32; 2],
) -> Vec<Connector> {
    places
        .filter_map(|(key, [x, y, w, h])| {
            let (task, instance) = graph_node(tasks, key.strip_prefix("n:")?.strip_suffix(".t0")?)?;
            let state = match instance {
                Some(key) => task.instances.iter().find(|i| i.key == key)?.state(),
                None => task.state(),
            };
            Some(Connector {
                rect: [
                    x - across + GAP,
                    y - down,
                    w + 2.0 * (across - GAP),
                    h + 2.0 * down,
                ],
                climbs: task.kind == "agent",
                seat: Seat::of(state),
            })
        })
        .collect()
}

pub(crate) fn label() -> Color {
    theme::hex("#060405")
}

fn noise(x: f32, y: f32) -> f32 {
    ((x * 12.9898 + y * 78.233).sin() * 43_758.547).rem_euclid(1.0)
}

fn heat(nodes: &[Connector], at: [f32; 2], ragged: f32) -> Option<Color> {
    let from = |seat: Seat, reach: f32| {
        nodes
            .iter()
            .filter(|node| node.seat == seat)
            .map(|node| 1.0 - node.distance(at) / reach)
            .fold(0.0, f32::max)
    };
    Field::Breach
        .ink(from(Seat::Severed, BREACH) - ragged)
        .or_else(|| Field::Operation.ink(from(Seat::Live, GLOW) - ragged * 0.4))
}

fn field(nodes: &[Connector], [w, h]: [f32; 2]) -> Shape {
    let dx = CELL.max((w * h / MOST_CELLS).sqrt());
    let r = dx / 3f32.sqrt();
    let dy = r * 1.5;
    let mut fills = Shape::new();
    let mut wires = Vec::new();
    for line in 0..=(h / dy) as i32 {
        let shift = if line % 2 == 0 { 0.0 } else { dx / 2.0 };
        for at in 0..=(w / dx) as i32 {
            let cell = [at as f32 * dx + shift, line as f32 * dy];
            let near = [cell[0] - REACH, cell[1] - REACH];
            let Some((distance, seat)) = nodes
                .iter()
                .map(|node| (node.distance(near), node.seat))
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .filter(|(distance, _)| *distance < REACH)
            else {
                continue;
            };
            let ragged = noise(at as f32, line as f32) * 0.35;
            let ink = heat(nodes, near, ragged);
            if let Some(ink) = ink {
                fills = fills.fill(
                    pointy(cell[0], cell[1], r * 0.92).to_vec(),
                    ink.alpha(ink.a * 0.6),
                );
            }
            wires.push((cell, seat.wire().alpha(0.55 * (1.0 - distance / REACH))));
        }
    }
    wires.into_iter().fold(fills, |shape, ([x, y], ink)| {
        shape.stroke_with(
            pointy(x, y, r)[..4].to_vec(),
            false,
            1.0,
            LineCap::Butt,
            ink,
        )
    })
}

fn slabs(nodes: &[Connector], p: &Paint) -> Shape {
    let tab = theme::hex("#e8902f");
    let void = label();
    nodes.iter().fold(Shape::new(), |shape, node| {
        let [x, y, w, h] = node.rect;
        let rise = (w * 0.1).min(h * 0.36);
        let (left, right) = if node.climbs {
            (rise / 2.0, -rise / 2.0)
        } else {
            (-rise / 2.0, rise / 2.0)
        };
        let slope = (right - left) / w.max(1.0);
        let slab = |x0: f32, x1: f32, top: f32, bottom: f32| {
            let lift = |at: f32| left + (at - x) * slope;
            vec![
                [x0, top + lift(x0)],
                [x1, top + lift(x1)],
                [x1, bottom + lift(x1)],
                [x0, bottom + lift(x0)],
            ]
        };
        let shape = shape
            .fill(slab(x - 2.0, x + w + 2.0, y - 2.0, y + h + 2.0), void)
            .fill(slab(x, x + w, y, y + h), node.seat.slab(p));
        shape
            .fill(slab(x - 2.0, x + 14.0, y - 7.0, y + 4.0), void)
            .fill(slab(x - 2.0, x + 12.0, y - 7.0, y + 2.0), tab)
    })
}

pub(crate) fn under<'a>(
    tasks: &[TaskView],
    places: impl Iterator<Item = (&'a str, [f32; 4])>,
    pad: [f32; 2],
    [w, h]: [f32; 2],
    p: &Paint,
) -> El {
    let nodes = connectors(tasks, places, pad);
    let around = [w + 2.0 * REACH, h + 2.0 * REACH];
    el().key("synapse")
        .absolute(0.0, 0.0)
        .size(w, h)
        .child(
            canvas(field(&nodes, around))
                .size(around[0], around[1])
                .absolute(-REACH, -REACH),
        )
        .child(canvas(slabs(&nodes, p)).size(w, h).absolute(0.0, 0.0))
}

#[cfg(test)]
mod tests {
    use crate::ui::skin::evangelion::synapse::*;

    fn node(seat: Seat) -> Connector {
        Connector {
            rect: [100.0, 100.0, 80.0, 30.0],
            climbs: true,
            seat,
        }
    }

    #[test]
    fn only_failed_and_running_tasks_heat_the_field() {
        let hot = |seat: Seat| {
            (0..900)
                .map(|n| [(n % 30) as f32 * 10.0, (n / 30) as f32 * 10.0])
                .filter(|at| heat(&[node(seat)], *at, 0.0).is_some())
                .count()
        };
        assert_eq!(hot(Seat::Seated), 0);
        assert_eq!(hot(Seat::Open), 0);
        assert_eq!(hot(Seat::Bypassed), 0);
        assert!(hot(Seat::Live) > 0);
        assert!(hot(Seat::Severed) > hot(Seat::Live));
    }

    #[test]
    fn a_connector_is_nowhere_near_itself_inside_and_as_far_as_its_edge_outside() {
        let node = node(Seat::Open);
        assert_eq!(node.distance([120.0, 110.0]), 0.0);
        assert_eq!(node.distance([90.0, 110.0]), 10.0);
        assert_eq!(node.distance([183.0, 134.0]), 5.0);
    }
}
