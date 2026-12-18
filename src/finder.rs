//! Our model of the blocks of a window, which runs on the computer with ONNX Runtime. A version
//! up to contract 5 is two graphs. The first looks at the picture of the window, reduced to a
//! working size, with the edges of the full picture if the version asks for them, and gives
//! candidate frames, best first, with what it saw at each. The program takes the frames worth
//! going on with, leaving out near copies alone, and the second graph, a small graph network,
//! gives each of them its parent, its final score and whether it lies over others. A version of
//! contract 6 is one graph that gives all of that at once, a frame for each thing, with no near
//! copies to leave out. The program brings the frames back to the window's pixels and puts the
//! tree in order. The numbers of a version of the model are in its `model.json`.

use std::fs;
use std::path::Path;
use std::thread::available_parallelism;

use ort::session::Session;
use ort::session::builder::{GraphOptimizationLevel, SessionBuilder};
use ort::value::Tensor;
use serde::Deserialize;

use crate::blocks::{Found, Given, Tree, fitted, given};
use crate::geometry::Rect;
use crate::image::Image;
use crate::runtime::{self, Device};

/// The most threads a graph runs on.
const THREADS: usize = 8;
/// A narrower or lower box is no frame, in pixels of the reduced picture.
const LEAST: f32 = 2.0;
/// How small things on a window may get for the model, at most, as a share of their size at the
/// monitor's scale of 100%: as small as on the windows it has learned most from. A very wide
/// window at a small scale is reduced no further, or its text and bars go out of its reach.
const THINGS_AT_LEAST: f32 = 2.0 / 3.0;
/// How far a frame's side may be off a real edge: this share of the frame's width or height, at
/// least and at most these many pixels of the reduced picture. The model is off in proportion to
/// a frame, and a long reach would take a small frame to its neighbour's edge.
const OFF: f32 = 0.05;
const OFF_LEAST: f32 = 3.0;
const OFF_MOST: f32 = 24.0;

/// A version of the model, as its `model.json` describes it.
#[derive(Deserialize)]
struct Description {
    /// How the version and the program work together: up to 5 with two graphs, 6 with one.
    #[serde(default = "two_graphs")]
    contract: u32,
    files: Files,
    input: Input,
    /// Which candidates of the first of two graphs go on to the second.
    nodes: Option<Nodes>,
    /// The final score below which a frame goes.
    score: f32,
    /// How sure the model is to be that a frame lies over others.
    over: f32,
}

fn two_graphs() -> u32 {
    5
}

#[derive(Deserialize)]
struct Files {
    /// Of two graphs, the one of the frames and the one of their tree.
    frames: Option<String>,
    tree: Option<String>,
    /// The one graph.
    graph: Option<String>,
}

#[derive(Deserialize)]
struct Input {
    /// How far a window is reduced: a version up to contract 5 doesn't say.
    fit: Option<Fit>,
    long_side: u32,
    multiple: u32,
    /// How many planes the first graph takes: red, green and blue, with or without two of edges.
    #[serde(default = "colours_alone")]
    planes: usize,
    /// Smaller windows aren't looked at, across and down.
    smallest_window: (u32, u32),
}

fn colours_alone() -> usize {
    3
}

/// How far a window is reduced for the model.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Fit {
    /// Its long side to the working size, whatever the monitor's scale.
    LongSide,
    /// So too, but no further than things on it can be read at the monitor's scale.
    Scale,
}

#[derive(Deserialize)]
struct Nodes {
    min_score: f32,
    nms_iou: f32,
    max_nodes: usize,
}

/// The graphs of a version.
enum Graphs {
    /// The first gives candidate frames, and the second the tree of those that go on.
    Two { frames: Session, tree: Session, nodes: Nodes },
    /// One gives the frames, their scores, their parents and what lies over others.
    One(Session),
}

/// The model, loaded and ready.
pub struct Finder {
    graphs: Graphs,
    description: Description,
    device: Device,
}

impl Finder {
    /// Loads the model from its folder, with ONNX Runtime from its library: on the graphics card
    /// through the provider of WebGPU in `card`, if it is given and the card can, or on the
    /// processor.
    pub fn load(library: &Path, folder: &Path, card: Option<&Path>) -> Result<Finder, String> {
        let text = fs::read_to_string(folder.join("model.json")).map_err(|error| error.to_string())?;
        let mut description: Description = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        if ![3, 5].contains(&description.input.planes) {
            return Err(format!("A model of {} planes is unknown to this program", description.input.planes));
        }
        if description.contract > 6 {
            return Err(format!("A model of contract {} is unknown to this program", description.contract));
        }
        let environment = runtime::environment(library)?;
        let threads = available_parallelism().map_or(THREADS, usize::from).min(THREADS);
        // The threads of the two graphs don't wait on the processor: spinning, they get in each
        // other's way, and a window takes more than twice as long.
        let options = |builder: SessionBuilder| -> ort::Result<SessionBuilder> {
            Ok(builder
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_intra_threads(threads)?
                .with_inter_threads(1)?
                .with_intra_op_spinning(false)?)
        };
        let mut device = Device::Processor;
        let mut session = |file: &str| {
            let (session, on) = runtime::session(&environment, &folder.join(file), card, options)?;
            device = on;
            Ok::<Session, String>(session)
        };
        let graphs = if description.contract == 6 {
            match (&description.files.graph, description.input.fit) {
                (Some(graph), Some(_)) => Graphs::One(session(graph)?),
                _ => return Err("A model of one graph names it and says how a window is fitted".into()),
            }
        } else {
            match (&description.files.frames, &description.files.tree, description.nodes.take()) {
                (Some(frames), Some(tree), Some(nodes)) => Graphs::Two { frames: session(frames)?, tree: session(tree)?, nodes },
                _ => return Err("A model of two graphs names both and says which candidates go on".into()),
            }
        };
        Ok(Finder { graphs, description, device })
    }

    /// Where the model runs.
    pub fn device(&self) -> Device {
        self.device
    }

    /// The tree of the blocks that the model finds on the picture of a window, on a monitor of
    /// that scale.
    pub fn find(&mut self, picture: &Image, scale: f32) -> Result<Tree, String> {
        Ok(Tree::from_given(&self.answer(picture, scale)?))
    }

    /// The blocks the model gives for the picture of a window, on a monitor of that scale, as the
    /// program of models answers the task `find_blocks/1`: those it is sure enough of, each with
    /// its parent among them.
    pub fn answer(&mut self, picture: &Image, scale: f32) -> Result<Vec<Given>, String> {
        let (mut found, ratio) = self.found(picture, scale)?;
        let least = self.description.score;
        if let Graphs::One(_) = self.graphs {
            // A frame for each thing, as the model has placed it: going to the real edges made it
            // worse, and a parent and its only child are what it gave.
            return Ok(given(&found, least, false));
        }
        for block in found.iter_mut().filter(|block| block.score >= least) {
            let (across, down) = (reach(block.rect.width(), ratio), reach(block.rect.height(), ratio));
            block.rect = fitted(picture, block.rect, across, down);
        }
        Ok(given(&found, least, true))
    }

    /// What the model says of a window's picture, in pixels of the window, and how far the
    /// picture was reduced for it.
    fn found(&mut self, picture: &Image, scale: f32) -> Result<(Vec<Found>, f32), String> {
        let Finder { graphs, description, .. } = self;
        let Description { input, over, .. } = &*description;
        let (least_wide, least_high) = input.smallest_window;
        if picture.width < least_wide || picture.height < least_high {
            return Ok((Vec::new(), 1.0));
        }
        let (ratio, (wide, high), (across, down)) = sizes(picture, input, scale);
        let mut all = planes(picture, (wide, high), (across, down));
        if input.planes == 5 {
            all.extend(edges(picture, (wide, high), (across, down)));
        }
        let tensor = Tensor::from_array(([1usize, input.planes, down, across], all)).map_err(|error| error.to_string())?;
        let size = (picture.width, picture.height);
        let (frames, tree, nodes) = match graphs {
            Graphs::One(graph) => {
                let outputs = graph.run(ort::inputs!["image" => tensor]).map_err(|error| error.to_string())?;
                let (_, boxes) = outputs["boxes"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
                let (_, scores) = outputs["scores"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
                let (_, lying) = outputs["over"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
                let (_, parents) = outputs["parent"].try_extract_tensor::<i64>().map_err(|error| error.to_string())?;
                return Ok((rows(boxes, scores, lying, parents, *over, ratio, size), ratio));
            }
            Graphs::Two { frames, tree, nodes } => (frames, tree, nodes),
        };
        let outputs = frames.run(ort::inputs!["image" => tensor]).map_err(|error| error.to_string())?;
        let (_, boxes) = outputs["boxes"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
        let (_, scores) = outputs["scores"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
        let (shape, seen) = outputs["features"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
        let length = shape[1] as usize;
        let chosen = chosen(boxes, scores, (wide as f32, high as f32), nodes);
        if chosen.is_empty() {
            return Ok((Vec::new(), ratio));
        }
        let count = chosen.len();
        let features: Vec<f32> = chosen.iter().flat_map(|(row, _)| seen[row * length..][..length].iter().copied()).collect();
        let places: Vec<f32> = chosen.iter().flat_map(|(_, frame)| *frame).collect();
        let inputs = (
            Tensor::from_array(([count, 4usize], places)).map_err(|error| error.to_string())?,
            Tensor::from_array(([count, length], features)).map_err(|error| error.to_string())?,
            Tensor::from_array(([2usize], vec![wide as f32, high as f32])).map_err(|error| error.to_string())?,
        );
        let outputs = tree
            .run(ort::inputs!["boxes" => inputs.0, "features" => inputs.1, "size" => inputs.2])
            .map_err(|error| error.to_string())?;
        let (_, parents) = outputs["parent"].try_extract_tensor::<i64>().map_err(|error| error.to_string())?;
        let (_, final_scores) = outputs["score"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
        let (_, lying) = outputs["over"].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
        let found = chosen.iter().enumerate().map(|(node, (_, place))| Found {
            id: node as u32 + 1,
            parent: (parents[node] + 1) as u32,
            rect: back(place, ratio, size),
            score: final_scores[node],
            over: lying[node] >= *over,
        });
        Ok((found.collect(), ratio))
    }
}

/// What one graph says of a window, in pixels of the window, every row of it, best first. A row
/// less sure than the version wants stays, for its children to pass through to its parent, and so
/// does a frame left with no width or height, sure of nothing. A parent is a row or -1, the window.
fn rows(boxes: &[f32], scores: &[f32], lying: &[f32], parents: &[i64], over: f32, ratio: f32, size: (u32, u32)) -> Vec<Found> {
    let rows = boxes.chunks_exact(4).zip(scores).zip(lying).zip(parents);
    rows.enumerate()
        .map(|(row, (((place, score), lying), parent))| {
            let rect = back(place, ratio, size);
            let empty = rect.width() <= 0 || rect.height() <= 0;
            Found {
                id: row as u32 + 1,
                parent: u32::try_from(parent + 1).unwrap_or(0),
                rect,
                score: if empty { f32::NEG_INFINITY } else { *score },
                over: *lying >= over,
            }
        })
        .collect()
}

/// A frame on the reduced picture, left, top, right and bottom, in pixels of the window of that
/// size, within it.
fn back(place: &[f32], ratio: f32, (width, height): (u32, u32)) -> Rect {
    let side = |value: f32, size: u32| ((value / ratio + 0.5).floor() as i32).clamp(0, size as i32);
    Rect::new(side(place[0], width), side(place[1], height), side(place[2], width), side(place[3], height))
}

/// How far the sides at either end of a frame's width or height may go to a real edge, in pixels
/// of the window.
fn reach(size: i32, ratio: f32) -> i32 {
    ((size as f32 * ratio * OFF).clamp(OFF_LEAST, OFF_MOST) / ratio).ceil() as i32
}

/// How far the picture of a window on a monitor of that scale is reduced, how large that makes
/// it, and how large its tensor is.
fn sizes(picture: &Image, input: &Input, scale: f32) -> (f32, (usize, usize), (usize, usize)) {
    let working = input.long_side as f32 / picture.width.max(picture.height) as f32;
    let ratio = match input.fit.unwrap_or(Fit::Scale) {
        Fit::LongSide => working,
        Fit::Scale => working.max(THINGS_AT_LEAST / scale),
    }
    .min(1.0);
    let wide = ((picture.width as f32 * ratio + 0.5).floor() as usize).max(1);
    let high = ((picture.height as f32 * ratio + 0.5).floor() as usize).max(1);
    let multiple = input.multiple as usize;
    (ratio, (wide, high), (wide.next_multiple_of(multiple), high.next_multiple_of(multiple)))
}

/// The picture as the first graph takes it, in planes of red, green and blue, top row first:
/// `reduced` is how large it is to be, by the average of the area under each new pixel, and
/// `whole` how large the tensor is, what is left of it staying 0.
fn planes(picture: &Image, reduced: (usize, usize), whole: (usize, usize)) -> Vec<u8> {
    let ((wide, high), (across, down)) = (reduced, whole);
    let (old_wide, old_high) = (picture.width as usize, picture.height as usize);
    let mut planes = vec![0; 3 * across * down];
    // A plane's place of a pixel.
    let at = |plane: usize, x: usize, y: usize| plane * across * down + y * across + x;
    if (wide, high) == (old_wide, old_high) {
        for (y, row) in picture.pixels.chunks_exact(picture.stride()).enumerate() {
            for (x, pixel) in row.chunks_exact(4).enumerate() {
                for plane in 0..3 {
                    planes[at(plane, x, y)] = pixel[2 - plane];
                }
            }
        }
        return planes;
    }
    let (columns, rows) = (shares(old_wide, wide), shares(old_high, high));
    let mut sums = vec![0.0f32; 3 * wide * high];
    let mut line = vec![0.0f32; 3 * wide];
    let mut next = 0;
    for (y, row) in picture.pixels.chunks_exact(picture.stride()).enumerate() {
        line.fill(0.0);
        for share in &columns {
            let pixel = &row[share.old * 4..][..3];
            for plane in 0..3 {
                line[share.new * 3 + plane] += share.part * f32::from(pixel[2 - plane]);
            }
        }
        while next < rows.len() && rows[next].old == y {
            let share = &rows[next];
            for (sum, value) in sums[share.new * 3 * wide..][..3 * wide].iter_mut().zip(&line) {
                *sum += share.part * value;
            }
            next += 1;
        }
    }
    // Rounded as the model's training rounded: half up by a whole ratio, half to even by any other.
    let whole = old_wide.is_multiple_of(wide) && old_high.is_multiple_of(high);
    let rounded = |sum: f32| if whole { (sum + 0.5).floor() } else { sum.round_ties_even() };
    for y in 0..high {
        for x in 0..wide {
            for plane in 0..3 {
                planes[at(plane, x, y)] = rounded(sums[(y * wide + x) * 3 + plane]) as u8;
            }
        }
    }
    planes
}

/// The two planes of edges as the first graph takes them, across and then down: what the reduction
/// destroys, a line a pixel wide and a wall of a few grey levels in a dark window. They are made at
/// the window's full size: each pixel of `reduced` takes the largest step between neighbouring
/// pixels under it, in the channel that differs most, on a scale on which a step in the dark
/// counts like a step in the light. What is left of `whole` stays 0.
fn edges(picture: &Image, reduced: (usize, usize), whole: (usize, usize)) -> Vec<u8> {
    let ((wide, high), (across, down)) = (reduced, whole);
    let (old_wide, old_high) = (picture.width as usize, picture.height as usize);
    let step = |a: &[u8], b: &[u8]| a.iter().zip(b).take(3).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
    let columns: Vec<usize> = (0..old_wide).map(|x| x * wide / old_wide).collect();
    let mut edges = vec![0u8; 2 * across * down];
    let (sideways, upright) = edges.split_at_mut(across * down);
    let mut above: Option<&[u8]> = None;
    for (y, row) in picture.pixels.chunks_exact(picture.stride()).enumerate() {
        let start = y * high / old_high * across;
        for (x, pixel) in row.chunks_exact(4).enumerate() {
            let at = start + columns[x];
            if x > 0 {
                sideways[at] = sideways[at].max(step(pixel, &row[(x - 1) * 4..]));
            }
            if let Some(above) = above {
                upright[at] = upright[at].max(step(pixel, &above[x * 4..]));
            }
        }
        above = Some(row);
    }
    let scale: [u8; 256] = std::array::from_fn(|step| (255.0 * (1.0 + step as f64).log2() / 8.0 + 0.5).floor() as u8);
    edges.iter_mut().for_each(|value| *value = scale[usize::from(*value)]);
    edges
}

/// How much of a new pixel an old one makes up, along one side.
struct Share {
    new: usize,
    old: usize,
    part: f32,
}

/// The shares of the old pixels in the new ones when a side is reduced, by new and then old pixel.
fn shares(old: usize, new: usize) -> Vec<Share> {
    let scale = old as f64 / new as f64;
    let mut shares = Vec::with_capacity(old + new);
    for pixel in 0..new {
        let (start, end) = (pixel as f64 * scale, (pixel + 1) as f64 * scale);
        for under in start.floor() as usize..(end.ceil() as usize).min(old) {
            let covered = end.min((under + 1) as f64) - start.max(under as f64);
            if covered > 1e-9 {
                shares.push(Share { new: pixel, old: under, part: (covered / scale) as f32 });
            }
        }
    }
    shares
}

/// Which candidates go on, with their frames kept within the picture: they come best first, and
/// a near copy of a better one stays out. Frames inside one another are kept: many children
/// overlap their parents a good deal, and only the second graph tells a copy from a child.
fn chosen(boxes: &[f32], scores: &[f32], (wide, high): (f32, f32), nodes: &Nodes) -> Vec<(usize, [f32; 4])> {
    let mut chosen: Vec<(usize, [f32; 4])> = Vec::new();
    for (row, (place, score)) in boxes.chunks_exact(4).zip(scores).enumerate() {
        if *score < nodes.min_score {
            break;
        }
        let frame = [place[0].clamp(0.0, wide), place[1].clamp(0.0, high), place[2].clamp(0.0, wide), place[3].clamp(0.0, high)];
        if frame[2] - frame[0] < LEAST || frame[3] - frame[1] < LEAST {
            continue;
        }
        if chosen.iter().any(|(_, kept)| overlap(&frame, kept) >= nodes.nms_iou) {
            continue;
        }
        chosen.push((row, frame));
        if chosen.len() == nodes.max_nodes {
            break;
        }
    }
    chosen
}

/// The area two frames share over the area they cover together.
fn overlap(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let across = a[2].min(b[2]) - a[0].max(b[0]);
    let down = a[3].min(b[3]) - a[1].max(b[1]);
    if across <= 0.0 || down <= 0.0 {
        return 0.0;
    }
    let common = across * down;
    common / ((a[2] - a[0]) * (a[3] - a[1]) + (b[2] - b[0]) * (b[3] - b[1]) - common)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::*;
    use crate::update::Hash;

    fn picture(width: u32, height: u32, color: impl Fn(u32, u32) -> [u8; 3]) -> Image {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let [red, green, blue] = color(x, y);
                pixels.extend_from_slice(&[blue, green, red, 255]);
            }
        }
        Image { width, height, pixels }
    }

    #[test]
    fn a_picture_goes_into_planes_of_red_green_and_blue_with_the_rest_at_zero() {
        let shot = picture(2, 1, |x, _| if x == 0 { [10, 20, 30] } else { [40, 50, 60] });
        let planes = planes(&shot, (2, 1), (3, 2));
        assert_eq!(planes.len(), 18);
        assert_eq!(&planes[..3], &[10, 40, 0]);
        assert_eq!(&planes[6..9], &[20, 50, 0]);
        assert_eq!(&planes[12..15], &[30, 60, 0]);
        assert!(planes[3..6].iter().all(|&value| value == 0));
    }

    #[test]
    fn a_picture_is_reduced_by_the_average_of_the_area_under_each_pixel() {
        let shot = picture(4, 2, |x, _| [if x < 2 { 0 } else { 100 }, 200, 50]);
        let planes = planes(&shot, (2, 1), (2, 1));
        assert_eq!(planes, vec![0, 100, 200, 200, 50, 50]);
    }

    #[test]
    fn a_new_pixel_takes_a_part_of_the_old_ones_it_covers() {
        let shot = picture(3, 1, |x, _| [[0, 90, 180][x as usize], 0, 0]);
        let planes = planes(&shot, (2, 1), (2, 1));
        assert_eq!(&planes[..2], &[30, 150]);
    }

    #[test]
    fn the_shares_of_every_new_pixel_add_up_to_it() {
        for (old, new) in [(3840, 1280), (1366, 1280), (1921, 1280), (7, 3)] {
            let mut sums = vec![0.0; new];
            for share in shares(old, new) {
                sums[share.new] += share.part;
            }
            assert!(sums.iter().all(|sum| (sum - 1.0f32).abs() < 1e-4), "{old} to {new}");
        }
    }

    #[test]
    fn a_very_wide_window_at_a_small_scale_is_reduced_no_further_than_things_can_be_read() {
        let input = Input { fit: None, long_side: 1280, multiple: 32, planes: 5, smallest_window: (320, 200) };
        let reduced = |width, height, scale| sizes(&picture(width, height, |_, _| [0; 3]), &input, scale).1;
        assert_eq!(reduced(3440, 1400, 1.0), (2293, 933));
        assert_eq!(reduced(3440, 1400, 2.0), (1280, 521));
        // The long side rules where things are large enough on it.
        assert_eq!(reduced(1920, 1080, 1.0), (1280, 720));
        assert_eq!(reduced(3840, 2160, 2.0), (1280, 720));
        assert_eq!(reduced(1000, 700, 1.0), (1000, 700));
    }

    #[test]
    fn a_version_fitted_by_the_long_side_takes_no_notice_of_the_scale() {
        let input = Input { fit: Some(Fit::LongSide), long_side: 1280, multiple: 32, planes: 3, smallest_window: (320, 200) };
        let reduced = |width, height, scale| sizes(&picture(width, height, |_, _| [0; 3]), &input, scale).1;
        assert_eq!(reduced(3440, 1400, 1.0), (1280, 521));
        assert_eq!(reduced(1000, 700, 1.0), (1000, 700));
        let input = Input { fit: Some(Fit::Scale), ..input };
        assert_eq!(sizes(&picture(3440, 1400, |_, _| [0; 3]), &input, 1.0).1, (2293, 933));
    }

    #[test]
    fn a_frames_reach_grows_with_it_between_its_limits() {
        assert_eq!(reach(40, 1.0), 3);
        assert_eq!(reach(200, 1.0), 10);
        assert_eq!(reach(800, 1.0), 24);
        // A window reduced to two thirds: the same in pixels of the reduced picture.
        assert_eq!(reach(300, 2.0 / 3.0), 15);
        assert_eq!(reach(1500, 2.0 / 3.0), 36);
    }

    #[test]
    fn a_step_in_the_dark_counts_like_a_step_in_the_light() {
        let shot = picture(5, 1, |x, _| [[0, 1, 4, 19, 255][x as usize], 0, 0]);
        // Steps of 1, 3, 15 and 236 from the pixel on the left.
        assert_eq!(&edges(&shot, (5, 1), (5, 1))[..5], &[0, 32, 64, 128, 251]);
        let black_and_white = picture(2, 1, |x, _| [255 * x as u8; 3]);
        assert_eq!(&edges(&black_and_white, (2, 1), (2, 1))[..2], &[0, 255]);
    }

    #[test]
    fn the_channel_that_differs_most_makes_an_edge() {
        let shot = picture(2, 1, |x, _| [10, 10 + 3 * x as u8, 10 + x as u8]);
        assert_eq!(&edges(&shot, (2, 1), (2, 1))[..2], &[0, 64]);
    }

    #[test]
    fn the_first_column_and_row_have_no_edge_and_the_second_plane_goes_down() {
        let shot = picture(2, 2, |x, y| [15 * (x + y) as u8, 0, 0]);
        assert_eq!(edges(&shot, (2, 2), (2, 2)), vec![0, 128, 0, 128, 0, 0, 128, 128]);
    }

    #[test]
    fn a_line_a_pixel_wide_survives_the_reduction_and_the_padding_stays_empty() {
        let shot = picture(4, 2, |x, _| [if x == 1 { 15 } else { 0 }, 0, 0]);
        let found = edges(&shot, (2, 1), (4, 2));
        assert_eq!(found.len(), 16);
        assert_eq!(&found[..2], &[128, 128]);
        assert!(found[2..].iter().all(|value| *value == 0));
    }

    #[test]
    fn a_version_says_how_many_planes_it_takes() {
        let input = r#"{ "long_side": 1920, "multiple": 32, "planes": 5, "smallest_window": [320, 200] }"#;
        assert_eq!(serde_json::from_str::<Input>(input).unwrap().planes, 5);
        let input = r#"{ "long_side": 1280, "multiple": 32, "smallest_window": [320, 200] }"#;
        assert_eq!(serde_json::from_str::<Input>(input).unwrap().planes, 3);
    }

    fn nodes() -> Nodes {
        Nodes { min_score: 0.1, nms_iou: 0.8, max_nodes: 3 }
    }

    #[test]
    fn near_copies_stay_out_and_frames_inside_one_another_stay_in() {
        let boxes = [0., 0., 100., 100., 1., 1., 99., 99., 10., 10., 90., 60.];
        let found = chosen(&boxes, &[0.9, 0.8, 0.7], (200.0, 200.0), &nodes());
        assert_eq!(found.iter().map(|(row, _)| *row).collect::<Vec<_>>(), [0, 2]);
    }

    #[test]
    fn candidates_end_at_the_least_score_and_the_most_nodes() {
        let boxes = [0., 0., 10., 10., 20., 0., 30., 10., 40., 0., 50., 10., 60., 0., 70., 10.];
        assert_eq!(chosen(&boxes[..12], &[0.9, 0.2, 0.05], (100.0, 100.0), &nodes()).len(), 2);
        assert_eq!(chosen(&boxes, &[0.9, 0.8, 0.7, 0.6], (100.0, 100.0), &nodes()).len(), 3);
    }

    #[test]
    fn a_frame_is_kept_within_the_picture_and_too_thin_a_one_goes() {
        let boxes = [-5., -5., 500., 50., 10., 10., 11., 90.];
        let found = chosen(&boxes, &[0.9, 0.8], (100.0, 100.0), &nodes());
        assert_eq!(found, vec![(0, [0., 0., 100., 50.])]);
    }

    #[test]
    fn a_description_is_read_as_model_json_has_it() {
        let text = r#"{
          "contract": 4, "version": "0.1", "files": { "frames": "areas-frames.onnx", "tree": "areas-tree.onnx" },
          "input": { "long_side": 1280, "resize": "area", "multiple": 32, "pad": 0, "type": "uint8", "smallest_window": [320, 200] },
          "frames": { "candidates": 1024, "features": 53 },
          "nodes": { "min_score": 0.05, "nms_iou": 0.8, "max_nodes": 128 },
          "score": 0.3, "over": 0.5
        }"#;
        let read: Description = serde_json::from_str(text).unwrap();
        assert_eq!((read.input.long_side, read.input.smallest_window), (1280, (320, 200)));
        assert_eq!((read.nodes.as_ref().unwrap().max_nodes, read.score), (128, 0.3));
        assert_eq!((read.contract, read.input.fit), (4, None));
    }

    #[test]
    fn a_version_of_one_graph_is_read_as_contract_6_has_it() {
        let text = r#"{
          "contract": 6, "name": "ainitShot Blocks", "version": "dfine-early", "made": "2026-11-08",
          "files": { "graph": "areas.onnx" },
          "input": { "fit": "long_side", "long_side": 1280, "resize": "area", "multiple": 32, "pad": 0, "type": "uint8", "planes": 3, "smallest_window": [320, 200] },
          "queries": 300, "score": 0.5, "over": 0.5, "heads": { "over": false, "parent": false }
        }"#;
        let read: Description = serde_json::from_str(text).unwrap();
        assert_eq!((read.contract, read.input.fit, read.input.planes), (6, Some(Fit::LongSide), 3));
        assert_eq!((read.files.graph.as_deref(), read.files.frames.as_deref()), (Some("areas.onnx"), None));
        assert!(read.nodes.is_none());
        let scale = text.replace(r#""fit": "long_side""#, r#""fit": "scale""#);
        assert_eq!(serde_json::from_str::<Description>(&scale).unwrap().input.fit, Some(Fit::Scale));
    }

    #[test]
    fn the_rows_of_one_graph_come_back_to_the_window_with_their_parents() {
        // A window reduced to a half: a panel, a card in it, a frame with no height, and a row
        // whose parent is the frame with no height.
        let boxes = [0., 0., 400., 300., 10.2, 10.7, 100., 60., 20., 20., 80., 20.2, 22., 21., 30., 29.];
        let found = rows(&boxes, &[0.9, 0.8, 0.7, 0.6], &[0.0, 0.7, 0.0, 0.0], &[-1, 0, 1, 2], 0.5, 0.5, (700, 500));
        let ids: Vec<(u32, u32)> = found.iter().map(|block| (block.id, block.parent)).collect();
        assert_eq!(ids, [(1, 0), (2, 1), (3, 2), (4, 3)]);
        assert_eq!(found[0].rect, Rect::new(0, 0, 700, 500));
        assert_eq!(found[1].rect, Rect::new(20, 21, 200, 120));
        assert_eq!((found[0].over, found[1].over), (false, true));
        assert_eq!(found[2].score, f32::NEG_INFINITY);
        let tree = Tree::as_found(&found, 0.5);
        assert_eq!(tree.lit(crate::geometry::Point::new(50, 50), 1.0), Some(Rect::new(44, 42, 60, 58)));
    }

    /// The reference goes by the long side alone, which this scale leaves as it is.
    const REFERENCE_SCALE: f32 = 2.0;

    /// Runs a version of the model on the windows of its folder `check` and compares what comes
    /// with what the reference in Python made of them. It needs ONNX Runtime and the model, so it
    /// runs only when asked: `BLOCKS_MODEL=<folder> ONNX_RUNTIME=<onnxruntime.dll> cargo test -p
    /// ainitshot -- --ignored --exact --nocapture finder::tests::the_model_finds_what_its_reference_finds`.
    #[test]
    #[ignore]
    fn the_model_finds_what_its_reference_finds() {
        let folder = PathBuf::from(std::env::var_os("BLOCKS_MODEL").expect("BLOCKS_MODEL names a version's folder"));
        let library = PathBuf::from(std::env::var_os("ONNX_RUNTIME").expect("ONNX_RUNTIME names the library"));
        let mut finder = Finder::load(&library, &folder, None).unwrap();
        let (mut all, mut alike, mut to_the_byte) = (0, 0, 0);
        for entry in fs::read_dir(folder.join("check")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "png") {
                continue;
            }
            let shot = Image::from_png(&fs::read(&path).unwrap()).unwrap();
            let expected: serde_json::Value = serde_json::from_slice(&fs::read(path.with_extension("json")).unwrap()).unwrap();
            if let Some(reference) = expected["edges_sha256"].as_str() {
                let (_, reduced, whole) = sizes(&shot, &finder.description.input, REFERENCE_SCALE);
                let mut hash = Hash::default();
                hash.update(&edges(&shot, reduced, whole));
                assert_eq!(hash.hex(), reference, "the edges of {}", path.display());
                to_the_byte += 1;
            }
            let expected = expected["blocks"].as_array().unwrap();
            let started = Instant::now();
            let (found, _) = finder.found(&shot, REFERENCE_SCALE).unwrap();
            let seconds = started.elapsed().as_secs_f32();
            // The reference gives the frames that stay, with their nearest parents that stay.
            let least = finder.description.score;
            let kept_parent = |block: &Found| {
                let mut parent = block.parent;
                while parent != 0 && found[parent as usize - 1].score < least {
                    parent = found[parent as usize - 1].parent;
                }
                parent
            };
            let kept: Vec<&Found> = found.iter().filter(|block| block.score >= least).collect();
            let same = |block: &&serde_json::Value| {
                let want: Vec<i64> = block["box"].as_array().unwrap().iter().map(|side| side.as_i64().unwrap()).collect();
                kept.iter().any(|mine| {
                    let rect = [mine.rect.left, mine.rect.top, mine.rect.right, mine.rect.bottom];
                    rect.iter().zip(&want).all(|(a, b)| (i64::from(*a) - b).abs() <= 3)
                        && i64::from(kept_parent(mine)) == block["parent"].as_i64().unwrap()
                })
            };
            let matched = expected.iter().filter(same).count();
            println!(
                "{}: {}x{}, {} blocks of the reference, {} here, {matched} the same, in {seconds:.3} s",
                path.file_stem().unwrap().to_string_lossy(),
                shot.width,
                shot.height,
                expected.len(),
                kept.len(),
            );
            for block in expected.iter().filter(|block| !same(block)) {
                println!("  not found: {block}");
            }
            for mine in &kept {
                let rect = [mine.rect.left, mine.rect.top, mine.rect.right, mine.rect.bottom];
                let there = expected.iter().any(|block| {
                    let want: Vec<i64> = block["box"].as_array().unwrap().iter().map(|side| side.as_i64().unwrap()).collect();
                    rect.iter().zip(&want).all(|(a, b)| (i64::from(*a) - b).abs() <= 3)
                });
                if !there {
                    println!("  only here: {rect:?} parent {} score {:.3}", kept_parent(mine), mine.score);
                }
            }
            all += expected.len();
            alike += matched;
        }
        println!("{alike} of {all} alike, the edges of {to_the_byte} windows to the byte");
        assert!(alike * 100 >= all * 95, "{alike} of {all}");
    }

    /// Runs a version of one graph on the windows of its folder `check` and compares every row of
    /// the graph and the tree after it with what the reference in Python made of them. Rows go by
    /// their frames, not their places: rows of nearly the same score can come in another order.
    /// Asked for as the test above, with `finder::tests::a_version_of_one_graph_gives_what_its_reference_gives`;
    /// with `WEBGPU_PROVIDER=<onnxruntime_providers_webgpu.dll>` the graph runs on the graphics card.
    #[test]
    #[ignore]
    fn a_version_of_one_graph_gives_what_its_reference_gives() {
        let folder = PathBuf::from(std::env::var_os("BLOCKS_MODEL").expect("BLOCKS_MODEL names a version's folder"));
        let library = PathBuf::from(std::env::var_os("ONNX_RUNTIME").expect("ONNX_RUNTIME names the library"));
        let card = std::env::var_os("WEBGPU_PROVIDER").map(PathBuf::from);
        let mut finder = Finder::load(&library, &folder, card.as_deref()).unwrap();
        println!("on {:?}", finder.device());
        let (over, least) = (finder.description.over, finder.description.score);
        let sides = |rect: Rect| [rect.left, rect.top, rect.right, rect.bottom];
        let near = |a: Rect, b: Rect| sides(a).iter().zip(sides(b)).all(|(a, b)| (a - b).abs() <= 1);
        let (mut rows_all, mut rows_alike, mut blocks_all, mut blocks_alike) = (0, 0, 0, 0);
        for entry in fs::read_dir(folder.join("check")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "png") {
                continue;
            }
            let shot = Image::from_png(&fs::read(&path).unwrap()).unwrap();
            let read = |extension: &str| -> serde_json::Value {
                serde_json::from_slice(&fs::read(path.with_extension(extension)).unwrap()).unwrap()
            };
            let (outputs, label) = (read("outputs.json"), read("json"));
            let numbers = |value: &serde_json::Value| -> Vec<f64> {
                value.as_array().unwrap().iter().flat_map(|item| item.as_array().cloned().unwrap_or(vec![item.clone()])).map(|item| item.as_f64().unwrap()).collect()
            };
            let (ratio, reduced, whole) = sizes(&shot, &finder.description.input, REFERENCE_SCALE);
            assert_eq!(numbers(&outputs["reduced"]), [reduced.0 as f64, reduced.1 as f64], "{}", path.display());
            assert_eq!(numbers(&outputs["tensor"]), [1.0, 3.0, whole.1 as f64, whole.0 as f64], "{}", path.display());
            assert!((f64::from(ratio) - outputs["ratio"].as_f64().unwrap()).abs() < 1e-6, "{}", path.display());
            let floats = |key: &str| -> Vec<f32> { numbers(&outputs[key]).into_iter().map(|value| value as f32).collect() };
            let parents: Vec<i64> = outputs["parent"].as_array().unwrap().iter().map(|parent| parent.as_i64().unwrap()).collect();
            let size = (shot.width, shot.height);
            let expected = rows(&floats("boxes"), &floats("scores"), &floats("over"), &parents, over, ratio, size);
            let started = Instant::now();
            let (mine, _) = finder.found(&shot, REFERENCE_SCALE).unwrap();
            let seconds = started.elapsed().as_secs_f32();
            let same_row = |a: &Found, b: &Found| {
                near(a.rect, b.rect) && (a.score == b.score || (a.score - b.score).abs() <= 0.001) && a.over == b.over
            };
            let rows_matched = expected.iter().filter(|row| mine.iter().any(|other| same_row(row, other))).count();
            // The tree: the frames that stay, each with the frame of its nearest parent that stays.
            let kept_parent = |block: &Found| {
                let mut parent = block.parent;
                while parent != 0 && mine[parent as usize - 1].score < least {
                    parent = mine[parent as usize - 1].parent;
                }
                (parent != 0).then(|| mine[parent as usize - 1].rect)
            };
            let kept: Vec<(Rect, Option<Rect>)> =
                mine.iter().filter(|block| block.score >= least).map(|block| (block.rect, kept_parent(block))).collect();
            let blocks = label["blocks"].as_array().unwrap();
            let rect_of = |block: &serde_json::Value| {
                let side: Vec<i32> = block["box"].as_array().unwrap().iter().map(|side| side.as_i64().unwrap() as i32).collect();
                Rect::new(side[0], side[1], side[2], side[3])
            };
            let wanted: Vec<(Rect, Option<Rect>)> = blocks
                .iter()
                .map(|block| {
                    let parent = blocks.iter().find(|other| other["id"] == block["parent"]).map(rect_of);
                    (rect_of(block), parent)
                })
                .collect();
            let same_block = |a: &(Rect, Option<Rect>), b: &(Rect, Option<Rect>)| {
                near(a.0, b.0)
                    && match (a.1, b.1) {
                        (Some(a), Some(b)) => near(a, b),
                        (a, b) => a.is_none() && b.is_none(),
                    }
            };
            let blocks_matched = wanted.iter().filter(|block| kept.iter().any(|mine| same_block(block, mine))).count();
            println!(
                "{}: {}x{}, rows {rows_matched} of {}, blocks {blocks_matched} of {} ({} here), in {seconds:.3} s",
                path.file_stem().unwrap().to_string_lossy(),
                shot.width,
                shot.height,
                expected.len(),
                wanted.len(),
                kept.len(),
            );
            for block in wanted.iter().filter(|block| !kept.iter().any(|mine| same_block(block, mine))) {
                println!("  not found: {:?} in {:?}", sides(block.0), block.1.map(sides));
            }
            rows_all += expected.len();
            rows_alike += rows_matched;
            blocks_all += wanted.len().max(kept.len());
            blocks_alike += blocks_matched;
        }
        println!("rows {rows_alike} of {rows_all} alike, blocks {blocks_alike} of {blocks_all}");
        assert!(rows_alike * 100 >= rows_all * 99, "rows {rows_alike} of {rows_all}");
        assert!(blocks_alike * 100 >= blocks_all * 99, "blocks {blocks_alike} of {blocks_all}");
    }
}
