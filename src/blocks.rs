//! The blocks of a window as the model of blocks finds them on its picture: cards, panels, tables,
//! rows, pictures and the groups they stand in, a tree with the window as its root. The model runs
//! in ainit Models, which gives the blocks it is sure enough of, each with its parent (the task
//! `find_blocks/1`). The program puts the tree in order and decides what lights up under the
//! mouse: that is our own code, and the model knows nothing of it. Coordinates are pixels of the
//! window's picture.

use crate::geometry::{Point, Rect};

/// How near two blocks the mouse is at their junction, at the scale of 100%.
const NEAR: f32 = 24.0;

/// A block as the model gives it, the answer of the task `find_blocks/1` of the program of models:
/// its frame, its parent, the place of another block of the list or nothing for the window, and
/// whether it lies over others.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Given {
    pub rect: Rect,
    pub parent: Option<usize>,
    pub over: bool,
}

/// The tree of a window's blocks, in order.
#[derive(Debug, Default)]
pub struct Tree {
    blocks: Vec<Given>,
    /// Every block's distance from the window.
    depths: Vec<usize>,
    /// The branches that lie over the others, the smallest first.
    branches: Vec<Vec<usize>>,
    /// All the other blocks.
    rest: Vec<usize>,
}

impl Tree {
    /// The frames of the blocks, in order, for tests that compare two trees.
    #[cfg(test)]
    pub fn rects(&self) -> Vec<Rect> {
        self.blocks.iter().map(|block| block.rect).collect()
    }

    /// The tree of the blocks a model gave: only the layers, the depths and what lights up are
    /// the program's. A parent that isn't in the list, or a block that comes back to itself
    /// through its parents, stands in the window.
    pub fn from_given(given: &[Given]) -> Tree {
        let mut blocks = given.to_vec();
        for (place, block) in blocks.iter_mut().enumerate() {
            block.parent = block.parent.filter(|&parent| parent < given.len() && parent != place);
        }
        cut_circles(&mut blocks);
        Tree::of(blocks)
    }

    fn of(blocks: Vec<Given>) -> Tree {
        let mut tree = Tree { blocks, ..Tree::default() };
        tree.depths = (0..tree.blocks.len()).map(|block| tree.chain(block).len() - 1).collect();
        let mut lying: Vec<usize> = (0..tree.blocks.len()).filter(|&block| tree.blocks[block].over).collect();
        lying.sort_by_key(|&block| tree.area(block));
        tree.branches = lying.into_iter().map(|top| tree.branch(top)).collect();
        let taken: Vec<usize> = tree.branches.iter().flatten().copied().collect();
        tree.rest = (0..tree.blocks.len()).filter(|block| !taken.contains(block)).collect();
        tree
    }

    /// The block and its parents, the one in the window last.
    fn chain(&self, block: usize) -> Vec<usize> {
        let mut chain = vec![block];
        while let Some(parent) = self.blocks[chain[chain.len() - 1]].parent {
            chain.push(parent);
        }
        chain
    }

    /// A block and all that is under it.
    fn branch(&self, top: usize) -> Vec<usize> {
        let mut branch = vec![top];
        let mut next = 0;
        while next < branch.len() {
            let upper = branch[next];
            branch.extend((0..self.blocks.len()).filter(|&block| self.blocks[block].parent == Some(upper)));
            next += 1;
        }
        branch
    }

    fn area(&self, block: usize) -> i64 {
        area(self.blocks[block].rect)
    }

    /// Whether the first block is a parent, at any distance, of the second.
    fn above(&self, upper: usize, lower: usize) -> bool {
        upper != lower && self.chain(lower).contains(&upper)
    }

    /// The nearest parent that blocks have in common: nothing for the window.
    fn common(&self, blocks: &[usize]) -> Option<usize> {
        let first = self.chain(*blocks.first()?);
        first.into_iter().skip(1).find(|&upper| blocks[1..].iter().all(|&block| self.above(upper, block)))
    }

    /// Of the blocks of a layer under the point, the deepest, and the smallest of equally deep ones.
    fn deepest(&self, layer: &[usize], p: Point) -> Option<usize> {
        let under = layer.iter().copied().filter(|&block| self.blocks[block].rect.contains(p));
        under.min_by_key(|&block| (std::cmp::Reverse(self.depths[block]), self.area(block)))
    }

    /// What lights up with the mouse at a point, at the monitor's scale: a block, or nothing for
    /// the window. Branches that lie over the others come first, the smallest of them; the mouse
    /// then stays within that layer. On a block, or in the empty place of a group, that block or
    /// group lights up. Outside all of them, near two neighbouring blocks, their nearest common
    /// parent does.
    pub fn lit(&self, p: Point, scale: f32) -> Option<Rect> {
        let on = |block: &usize| self.blocks[*block].rect.contains(p);
        let layer = self.branches.iter().find(|branch| branch.iter().any(on)).unwrap_or(&self.rest);
        let block = self.deepest(layer, p).or_else(|| {
            let near: Vec<usize> =
                layer.iter().copied().filter(|&block| away(self.blocks[block].rect, p) as f32 <= NEAR * scale).collect();
            // Only the lowest count: a group is near because its blocks are.
            let lowest: Vec<usize> =
                near.iter().copied().filter(|&block| !near.iter().any(|&other| self.above(block, other))).collect();
            if lowest.len() >= 2 { self.common(&lowest) } else { None }
        });
        block.map(|block| self.blocks[block].rect)
    }
}

fn area(rect: Rect) -> i64 {
    i64::from(rect.width()) * i64::from(rect.height())
}

/// How far a point is from a box: 0 on it, otherwise the farther of the two axes.
fn away(rect: Rect, p: Point) -> i32 {
    (rect.left - p.x).max(p.x + 1 - rect.right).max(rect.top - p.y).max(p.y + 1 - rect.bottom).max(0)
}

/// A block whose parents lead back to it stands in the window.
fn cut_circles(blocks: &mut [Given]) {
    for block in 0..blocks.len() {
        let mut upper = blocks[block].parent;
        let mut steps = 0;
        while let Some(parent) = upper {
            steps += 1;
            if steps > blocks.len() {
                blocks[block].parent = None;
                break;
            }
            upper = blocks[parent].parent;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block of the list at a place, with the place of its parent or nothing for the window.
    fn block(parent: Option<usize>, (left, top, right, bottom): (i32, i32, i32, i32)) -> Given {
        Given { rect: Rect::new(left, top, right, bottom), parent, over: false }
    }

    fn lying(parent: Option<usize>, rect: (i32, i32, i32, i32)) -> Given {
        Given { over: true, ..block(parent, rect) }
    }

    /// A column of two cards 12 px apart, the first with a picture in it; beside them a dense
    /// table, and a menu lying over the table and the gap.
    fn window() -> Tree {
        let blocks = [
            block(None, (20, 20, 320, 660)),
            block(Some(0), (20, 20, 320, 330)),
            block(Some(1), (30, 30, 310, 180)),
            block(Some(0), (20, 342, 320, 660)),
            block(None, (400, 20, 900, 145)),
            block(Some(4), (400, 20, 900, 45)),
            block(Some(4), (400, 45, 900, 70)),
            block(Some(4), (400, 70, 900, 95)),
            block(Some(4), (400, 95, 900, 120)),
            block(Some(4), (400, 120, 900, 145)),
            lying(None, (300, 60, 500, 200)),
            block(Some(10), (310, 70, 490, 100)),
        ];
        Tree::from_given(&blocks)
    }

    fn at(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
        window().lit(Point::new(x, y), 1.0).map(|rect| (rect.left, rect.top, rect.right, rect.bottom))
    }

    #[test]
    fn on_a_block_the_deepest_block_under_the_mouse_lights_up() {
        assert_eq!(at(100, 100), Some((30, 30, 310, 180)));
        assert_eq!(at(100, 500), Some((20, 342, 320, 660)));
        assert_eq!(at(700, 57), Some((400, 45, 900, 70)));
    }

    #[test]
    fn the_text_of_a_card_lights_up_the_card_and_its_picture_stays_a_block_of_its_own() {
        assert_eq!(at(100, 250), Some((20, 20, 320, 330)));
    }

    #[test]
    fn the_gap_between_two_blocks_is_the_empty_place_of_their_group() {
        assert_eq!(at(100, 336), Some((20, 20, 320, 660)));
    }

    #[test]
    fn a_place_outside_every_block_is_the_window() {
        assert_eq!(at(5, 5), None);
        assert_eq!(at(700, 400), None);
    }

    #[test]
    fn near_two_blocks_of_a_group_outside_it_the_group_lights_up() {
        assert_eq!(at(350, 332), None);
        assert_eq!(at(335, 336), Some((20, 20, 320, 660)));
    }

    #[test]
    fn what_lies_over_the_others_comes_first_whatever_is_under_it() {
        assert_eq!(at(350, 80), Some((310, 70, 490, 100)));
        assert_eq!(at(450, 150), Some((300, 60, 500, 200)));
    }

    #[test]
    fn an_empty_tree_has_only_the_window() {
        assert_eq!(Tree::from_given(&[]).lit(Point::new(10, 10), 1.0), None);
    }

    #[test]
    fn the_reach_of_a_junction_grows_with_the_scale() {
        let blocks = [block(None, (0, 0, 200, 100)), block(Some(0), (0, 0, 80, 100)), block(Some(0), (120, 0, 200, 100))];
        let tree = Tree::from_given(&blocks);
        // Outside the group on the right: near one block alone, and then near none.
        assert_eq!(tree.lit(Point::new(210, 50), 1.0), None);
        let wider = [block(None, (0, 0, 200, 100)), block(Some(0), (0, 0, 200, 40)), block(Some(0), (0, 60, 200, 100))];
        let tree = Tree::from_given(&wider);
        assert_eq!(tree.lit(Point::new(240, 50), 1.0), None);
        assert_eq!(tree.lit(Point::new(240, 50), 2.0), Some(Rect::new(0, 0, 200, 100)));
    }

    #[test]
    fn a_parent_that_isnt_there_is_the_window_and_a_circle_is_cut() {
        let blocks = [block(Some(9), (0, 0, 100, 100)), block(Some(2), (0, 0, 50, 50)), block(Some(1), (0, 0, 40, 40))];
        let tree = Tree::from_given(&blocks);
        assert_eq!(tree.blocks[0].parent, None);
        assert!(tree.lit(Point::new(10, 10), 1.0).is_some());
        assert!(tree.depths.iter().all(|&depth| depth < 3));
    }

    /// A block that names itself as its parent stands in the window.
    #[test]
    fn a_block_is_never_its_own_parent() {
        let tree = Tree::from_given(&[block(Some(0), (0, 0, 100, 100))]);
        assert_eq!(tree.blocks[0].parent, None);
        assert_eq!(tree.lit(Point::new(10, 10), 1.0), Some(Rect::new(0, 0, 100, 100)));
    }
}
