//! The bounds of all art while a gesture previews its edits.
//!
//! Each preview is a new document that shares every object it leaves alone with the document the gesture began from.
//! [`GestureBounds`] keeps the boxes of those objects, so a preview measures only the objects it changed.

use std::cell::OnceCell;
use std::sync::Weak;

use super::symbols::KeptKey;
use super::{Arc, Document, Node, NodeKind, Rect, SymbolBoxes};

/// The visual boxes of the objects in the document a gesture began from, each measured when a preview first needs it.
///
/// It holds that document weakly: the art is freed, and the document is edited in place, as without it.
pub struct GestureBounds {
    began: Weak<Document>,
    symbols: KeptKey,
    layers: Vec<Measured>,
}

/// The visual box of an object, and of its members once it changed.
#[derive(Default)]
struct Measured {
    visual: OnceCell<Option<Rect>>,
    members: OnceCell<Vec<Measured>>,
}

impl GestureBounds {
    /// Nothing measured yet, for a gesture that began from `began`.
    pub fn new(began: &Arc<Document>) -> Self {
        Self {
            began: Arc::downgrade(began),
            symbols: KeptKey::of(began, crate::hit::clip_region_inputs()),
            layers: began.layers.iter().map(|_| Measured::default()).collect(),
        }
    }

    /// Whether these are the boxes for a gesture that began from `began`.
    pub fn is_of(&self, began: &Arc<Document>) -> bool {
        std::ptr::eq(self.began.as_ptr(), Arc::as_ptr(began))
    }

    /// [`Document::art_bounds`] of `now`, a preview of the gesture that began from `began`.
    ///
    /// Art whose transformed symbols take more work to measure than one call may spend is estimated by both. The boxes kept
    /// from earlier previews leave more of that work for the rest, so this estimate can be closer.
    pub fn art_bounds(&self, began: &Arc<Document>, now: &Document) -> Option<Rect> {
        if !self.is_of(began) || !self.symbols.is_of(now, crate::hit::clip_region_inputs()) {
            return now.art_bounds();
        }
        let symbols = now.symbol_boxes();
        measured(&now.layers, &began.layers, &self.layers, &symbols).fold(None, |all, (_, layer)| craft_geom::union_opt(all, layer))
    }
}

/// `now` with their visual boxes, measured as [`Node::visual_bounds_with`] does: from `kept` for the objects of `began`, the
/// list `kept` is of, that are still there. Objects added or taken out in one place leave the others found.
fn measured<'a>(
    now: &'a [Arc<Node>],
    began: &'a [Arc<Node>],
    kept: &'a [Measured],
    symbols: &'a SymbolBoxes<'a>,
) -> impl Iterator<Item = (&'a Node, Option<Rect>)> {
    now.iter().enumerate().map(move |(i, node)| {
        let from_end = (i + began.len()).checked_sub(now.len());
        let same = |at: &usize| began.get(*at).is_some_and(|was| Arc::ptr_eq(was, node));
        let at = [Some(i), from_end].into_iter().flatten().find(same).unwrap_or(i);
        let visual = match (began.get(at), kept.get(at)) {
            (Some(was), Some(kept)) => kept.visual(node, was, symbols),
            _ => node.visual_bounds_with(symbols),
        };
        (node.as_ref(), visual)
    })
}

impl Measured {
    /// The visual box of `now`, which these are the boxes of while it is still the object `began`.
    fn visual(&self, now: &Arc<Node>, began: &Arc<Node>, symbols: &SymbolBoxes) -> Option<Rect> {
        if Arc::ptr_eq(now, began) {
            return *self.visual.get_or_init(|| now.visual_bounds_with(symbols));
        }
        if !measured_by_members(now) || !measured_by_members(began) {
            return now.visual_bounds_with(symbols);
        }
        let were = began.editing_children();
        let kept = self.members.get_or_init(|| were.iter().map(|_| Measured::default()).collect());
        now.visual_of_measured_members(measured(now.editing_children(), were, kept, symbols), Some(symbols))
    }
}

/// Whether the visual box of `node` is the one [`Node::visual_of_measured_members`] makes of its members' boxes: a layer or
/// group without a clipping path.
fn measured_by_members(node: &Node) -> bool {
    matches!(node.kind, NodeKind::Layer { clip: false, .. } | NodeKind::Group { clip: false, .. })
}

#[cfg(test)]
mod tests {
    use craft_geom::{Affine, Vec2, shapes};
    use vectorcraft_color::{Color, Paint};

    use super::*;
    use crate::{Appearance, NodeId, Symbol};

    /// A 10 by 10 square at (`x`, `x`) with a black stroke `stroke` wide.
    fn square(d: &mut Document, x: f64, stroke: f64) -> Node {
        let path = shapes::rectangle(Rect::new(x, x, x + 10.0, x + 10.0));
        Node::path(d.alloc_id(), path, Appearance::basic(Paint::None, Paint::solid(Color::BLACK), stroke))
    }

    fn shift(d: &mut Document, id: NodeId, by: f64) {
        d.node_mut(id).unwrap().transform(Affine::translate(Vec2::new(by, by)), false);
    }

    /// Each edit of a preview, checked against measuring the whole document. The boxes stay from one preview to the next.
    #[test]
    fn previews_measure_as_the_whole_document_does() {
        let mut d = Document::new(500.0, 500.0);
        let layer = d.layers[0].id;
        let art = square(&mut d, 0.0, 2.0);
        d.symbols.push(Symbol { dynamic: false, name: "Tile".into(), art: Arc::new(art) });
        let object = square(&mut d, 40.0, 4.0);
        let object = d.insert(Some(layer), usize::MAX, object).unwrap();
        let members = vec![Arc::new(square(&mut d, 100.0, 1.0)), Arc::new(square(&mut d, 200.0, 1.0))];
        let (first, last) = (members[0].id, members[1].id);
        let group = Node::group(d.alloc_id(), members);
        let group = d.insert(Some(layer), usize::MAX, group).unwrap();
        let xf = Affine::translate(Vec2::new(300.0, 300.0));
        let instance = Node::new(d.alloc_id(), NodeKind::SymbolInstance { symbol: "Tile".into(), xf });
        d.insert(Some(layer), usize::MAX, instance).unwrap();
        let began = Arc::new(d);
        let bounds = GestureBounds::new(&began);

        let mut boxes = vec![];
        let previews = ["nothing", "object", "member", "group", "on top", "below", "deleted", "paint", "clip", "hidden", "symbol", "no layers"];
        for preview in previews.into_iter().chain(previews) {
            let mut now = began.clone();
            let d = Arc::make_mut(&mut now);
            match preview {
                "object" => shift(d, object, -90.0),
                "member" => shift(d, last, 400.0),
                "group" => shift(d, group, -150.0),
                "on top" | "below" => {
                    let (x, index) = if preview == "on top" { (480.0, usize::MAX) } else { (-30.0, 0) };
                    let node = square(d, x, 6.0);
                    d.insert(Some(layer), index, node).unwrap();
                }
                "deleted" => drop(Arc::make_mut(&mut d.layers[0]).children_mut().unwrap().remove(0)),
                "paint" => d.node_mut(group).unwrap().appearance = Appearance::basic(Paint::None, Paint::solid(Color::BLACK), 300.0).into(),
                "clip" => {
                    if let NodeKind::Group { clip, .. } = &mut d.node_mut(group).unwrap().kind {
                        *clip = true;
                    }
                }
                "hidden" => d.node_mut(first).unwrap().visible = false,
                "symbol" => d.symbols[0].art = Arc::new(square(&mut Document::new(1.0, 1.0), 0.0, 400.0)),
                "no layers" => d.layers.clear(),
                _ => {}
            }
            let whole = now.art_bounds();
            assert_eq!(bounds.art_bounds(&began, &now), whole, "{preview}");
            boxes.push(whole);
        }
        assert!(boxes[1..].iter().filter(|b| **b != boxes[0]).count() > previews.len(), "the previews change the art's box: {boxes:?}");
        assert!(!bounds.is_of(&Arc::new(Document::clone(&began))), "another document's gesture measures its own art");
    }
}
