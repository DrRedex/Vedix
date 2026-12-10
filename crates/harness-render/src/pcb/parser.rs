//! Minimal KiCad 6/7/8 `.kicad_pcb` S-expression lowering into `PcbBoard`.
//!
//! Supported nodes: `version`, `net`, `segment`, `arc`, `via`, `gr_line`, `gr_rect`,
//! `gr_circle`, `gr_arc`, `gr_poly`, and `footprint`/`module` (`pad`, `fp_line`, `fp_rect`,
//! `fp_circle`, `fp_arc`, `fp_poly`). All unsupported KiCad nodes are safely ignored.

use nalgebra::Point2;

use crate::pcb::sexpr::{parse_sexpr, SExpr};
use crate::pcb::{
    Aabb2, PcbBoard, PcbGraphic, PcbLayer, PcbPad, PcbPadShape, PcbPadType, PcbTrack, PcbVia,
};
use crate::RenderError;

const ARC_SEGMENTS: usize = 16;

/// Parses a KiCad 6/7/8 `.kicad_pcb` S-expression string into a [`PcbBoard`].
pub fn parse_kicad_pcb(src: &str) -> Result<PcbBoard, RenderError> {
    let root = parse_sexpr(src)?;
    if root.head() != Some("kicad_pcb") {
        return Err(RenderError::PcbParse(
            "expected top-level (kicad_pcb ...) form".to_owned(),
        ));
    }

    let mut board = PcbBoard::default();
    let mut min_pt = Point2::new(f32::INFINITY, f32::INFINITY);
    let mut max_pt = Point2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);

    for node in root.items().iter().skip(1) {
        let Some(head) = node.head() else {
            continue;
        };
        match head {
            "version" => {
                if let Some(v) = node.items().get(1).and_then(SExpr::as_str) {
                    board.version = Some(v.to_owned());
                }
            }
            "net" => {
                if let (Some(id), Some(name)) = (
                    node.items().get(1).and_then(SExpr::as_u32),
                    node.items().get(2).and_then(SExpr::as_str),
                ) {
                    board.nets.insert(id, name.to_owned());
                }
            }
            "segment" => {
                if let Some(track) = parse_segment(node) {
                    expand_bounds(&mut min_pt, &mut max_pt, track.start_mm);
                    expand_bounds(&mut min_pt, &mut max_pt, track.end_mm);
                    board.tracks.push(track);
                }
            }
            "arc" => {
                let tracks = parse_copper_arc(node);
                for track in tracks {
                    expand_bounds(&mut min_pt, &mut max_pt, track.start_mm);
                    expand_bounds(&mut min_pt, &mut max_pt, track.end_mm);
                    board.tracks.push(track);
                }
            }
            "via" => {
                if let Some(via) = parse_via(node) {
                    let r = via.outer_diameter_mm * 0.5;
                    expand_bounds(
                        &mut min_pt,
                        &mut max_pt,
                        Point2::new(via.position_mm.x - r, via.position_mm.y - r),
                    );
                    expand_bounds(
                        &mut min_pt,
                        &mut max_pt,
                        Point2::new(via.position_mm.x + r, via.position_mm.y + r),
                    );
                    board.vias.push(via);
                }
            }
            "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" => {
                parse_graphic(node, head, None, &mut board.graphics, &mut min_pt, &mut max_pt);
            }
            "footprint" | "module" => {
                parse_footprint(node, &mut board, &mut min_pt, &mut max_pt);
            }
            // Safely ignore unsupported KiCad 6/7/8 nodes (general, paper, layers, setup, zone, etc.)
            _ => {}
        }
    }

    if min_pt.x.is_finite() && max_pt.x.is_finite() {
        let margin = 2.0;
        board.bounds_mm = Aabb2 {
            min: Point2::new(min_pt.x - margin, min_pt.y - margin),
            max: Point2::new(max_pt.x + margin, max_pt.y + margin),
        };
    } else {
        board.bounds_mm = Aabb2::default();
    }

    Ok(board)
}

#[derive(Clone, Copy)]
struct FootprintTransform {
    pos: Point2<f32>,
    rot_deg: f32,
}

impl FootprintTransform {
    fn apply(self, local: Point2<f32>) -> Point2<f32> {
        let rad = self.rot_deg.to_radians();
        let c = rad.cos();
        let s = rad.sin();
        // KiCad Y-down coordinate convention: +rot_deg rotates +X toward -Y.
        Point2::new(
            self.pos.x + local.x * c + local.y * s,
            self.pos.y - local.x * s + local.y * c,
        )
    }
}

fn parse_footprint(
    node: &SExpr<'_>,
    board: &mut PcbBoard,
    min_pt: &mut Point2<f32>,
    max_pt: &mut Point2<f32>,
) {
    let (fx, fy, frot) = node
        .find_child("at")
        .and_then(parse_at)
        .unwrap_or((0.0, 0.0, 0.0));
    let xform = FootprintTransform {
        pos: Point2::new(fx, fy),
        rot_deg: frot,
    };

    for child in node.items().iter().skip(1) {
        let Some(head) = child.head() else {
            continue;
        };
        match head {
            "pad" => {
                if let Some(pad) = parse_pad(child, xform) {
                    let r = (pad.size_mm[0].max(pad.size_mm[1])) * 0.5;
                    expand_bounds(
                        min_pt,
                        max_pt,
                        Point2::new(pad.position_mm.x - r, pad.position_mm.y - r),
                    );
                    expand_bounds(
                        min_pt,
                        max_pt,
                        Point2::new(pad.position_mm.x + r, pad.position_mm.y + r),
                    );
                    board.pads.push(pad);
                }
            }
            "fp_line" => parse_graphic(child, "gr_line", Some(xform), &mut board.graphics, min_pt, max_pt),
            "fp_rect" => parse_graphic(child, "gr_rect", Some(xform), &mut board.graphics, min_pt, max_pt),
            "fp_circle" => parse_graphic(child, "gr_circle", Some(xform), &mut board.graphics, min_pt, max_pt),
            "fp_arc" => parse_graphic(child, "gr_arc", Some(xform), &mut board.graphics, min_pt, max_pt),
            "fp_poly" => parse_graphic(child, "gr_poly", Some(xform), &mut board.graphics, min_pt, max_pt),
            // Safely ignore fp_text, property, model, uuid, etc.
            _ => {}
        }
    }
}

fn parse_segment(node: &SExpr<'_>) -> Option<PcbTrack> {
    let start_mm = node.find_child("start").and_then(parse_xy)?;
    let end_mm = node.find_child("end").and_then(parse_xy)?;
    let width_mm = parse_width(node).unwrap_or(0.2);
    let layer = parse_layer_child(node)?;
    let net_id = node
        .find_child("net")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_u32)
        .unwrap_or(0);

    Some(PcbTrack {
        start_mm,
        end_mm,
        width_mm,
        layer,
        net_id,
    })
}

fn parse_copper_arc(node: &SExpr<'_>) -> Vec<PcbTrack> {
    let Some(start) = node.find_child("start").and_then(parse_xy) else {
        return Vec::new();
    };
    let Some(mid) = node.find_child("mid").and_then(parse_xy) else {
        return Vec::new();
    };
    let Some(end) = node.find_child("end").and_then(parse_xy) else {
        return Vec::new();
    };
    let Some(layer) = parse_layer_child(node) else {
        return Vec::new();
    };
    let width_mm = parse_width(node).unwrap_or(0.2);
    let net_id = node
        .find_child("net")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_u32)
        .unwrap_or(0);

    let pts = tessellate_three_point_arc(start, mid, end, ARC_SEGMENTS);
    pts.windows(2)
        .map(|w| PcbTrack {
            start_mm: w[0],
            end_mm: w[1],
            width_mm,
            layer,
            net_id,
        })
        .collect()
}

fn parse_via(node: &SExpr<'_>) -> Option<PcbVia> {
    let (x, y, _) = node.find_child("at").and_then(parse_at)?;
    let outer_diameter_mm = node
        .find_child("size")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_f32)
        .unwrap_or(0.6);
    let drill_diameter_mm = node
        .find_child("drill")
        .and_then(parse_drill_diameter)
        .unwrap_or(outer_diameter_mm * 0.5);
    let net_id = node
        .find_child("net")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_u32)
        .unwrap_or(0);

    Some(PcbVia {
        position_mm: Point2::new(x, y),
        outer_diameter_mm,
        drill_diameter_mm,
        net_id,
    })
}

fn parse_pad(node: &SExpr<'_>, xform: FootprintTransform) -> Option<PcbPad> {
    let items = node.items();
    let number = items.get(1).and_then(SExpr::as_str)?.to_owned();
    let pad_type = match items.get(2).and_then(SExpr::as_str)? {
        "smd" => PcbPadType::Smd,
        "thru_hole" => PcbPadType::ThruHole,
        "np_thru_hole" => PcbPadType::NpThruHole,
        _ => PcbPadType::Smd,
    };
    let shape = match items.get(3).and_then(SExpr::as_str)? {
        "rect" => PcbPadShape::Rect,
        "roundrect" => PcbPadShape::RoundRect,
        "circle" => PcbPadShape::Circle,
        "oval" => PcbPadShape::Oval,
        _ => PcbPadShape::Rect,
    };

    let (lx, ly, prot) = node.find_child("at").and_then(parse_at)?;
    let position_mm = xform.apply(Point2::new(lx, ly));
    let rotation_rad = (xform.rot_deg + prot).to_radians();

    let size_pt = node.find_child("size").and_then(parse_xy)?;
    let size_mm = [size_pt.x, size_pt.y];

    let roundrect_ratio = node
        .find_child("roundrect_rratio")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_f32)
        .unwrap_or(0.25);

    let drill_diameter_mm = node
        .find_child("drill")
        .and_then(parse_drill_diameter)
        .unwrap_or(0.0);

    let mut on_front_cu = false;
    let mut on_back_cu = false;
    if let Some(layers) = node.find_child("layers") {
        for item in layers.items().iter().skip(1) {
            if let Some(l) = item.as_str() {
                match l {
                    "*.Cu" => {
                        on_front_cu = true;
                        on_back_cu = true;
                    }
                    "F.Cu" => on_front_cu = true,
                    "B.Cu" => on_back_cu = true,
                    _ => {}
                }
            }
        }
    } else if matches!(pad_type, PcbPadType::ThruHole) {
        on_front_cu = true;
        on_back_cu = true;
    } else if matches!(pad_type, PcbPadType::Smd) {
        on_front_cu = true;
    }

    let net_id = node
        .find_child("net")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_u32)
        .unwrap_or(0);

    Some(PcbPad {
        number,
        pad_type,
        shape,
        position_mm,
        rotation_rad,
        size_mm,
        roundrect_ratio,
        drill_diameter_mm,
        on_front_cu,
        on_back_cu,
        net_id,
    })
}

fn parse_graphic(
    node: &SExpr<'_>,
    kind: &str,
    xform: Option<FootprintTransform>,
    out: &mut Vec<PcbGraphic>,
    min_pt: &mut Point2<f32>,
    max_pt: &mut Point2<f32>,
) {
    let Some(layer) = parse_layer_child(node) else {
        return;
    };
    let width_mm = parse_width(node).unwrap_or(0.12);
    let filled = parse_filled(node);
    let map_pt = |p: Point2<f32>| -> Point2<f32> {
        match xform {
            Some(xf) => xf.apply(p),
            None => p,
        }
    };

    match kind {
        "gr_line" => {
            if let (Some(s), Some(e)) = (
                node.find_child("start").and_then(parse_xy),
                node.find_child("end").and_then(parse_xy),
            ) {
                let start_mm = map_pt(s);
                let end_mm = map_pt(e);
                expand_bounds(min_pt, max_pt, start_mm);
                expand_bounds(min_pt, max_pt, end_mm);
                out.push(PcbGraphic::Line {
                    start_mm,
                    end_mm,
                    width_mm,
                    layer,
                });
            }
        }
        "gr_rect" => {
            if let (Some(s), Some(e)) = (
                node.find_child("start").and_then(parse_xy),
                node.find_child("end").and_then(parse_xy),
            ) {
                if let Some(xf) = xform {
                    if xf.rot_deg.abs() > 1e-4 {
                        // Rotated footprint rect becomes a 4-vertex polygon
                        let corners = [
                            xf.apply(Point2::new(s.x, s.y)),
                            xf.apply(Point2::new(e.x, s.y)),
                            xf.apply(Point2::new(e.x, e.y)),
                            xf.apply(Point2::new(s.x, e.y)),
                        ];
                        for &c in &corners {
                            expand_bounds(min_pt, max_pt, c);
                        }
                        out.push(PcbGraphic::Poly {
                            points_mm: corners.to_vec(),
                            width_mm,
                            filled,
                            layer,
                        });
                        return;
                    }
                }
                let start_mm = map_pt(s);
                let end_mm = map_pt(e);
                expand_bounds(min_pt, max_pt, start_mm);
                expand_bounds(min_pt, max_pt, end_mm);
                out.push(PcbGraphic::Rect {
                    start_mm,
                    end_mm,
                    width_mm,
                    filled,
                    layer,
                });
            }
        }
        "gr_circle" => {
            if let (Some(c), Some(e)) = (
                node.find_child("center").and_then(parse_xy),
                node.find_child("end").and_then(parse_xy),
            ) {
                let center_mm = map_pt(c);
                let end_mm = map_pt(e);
                let radius_mm = (end_mm - center_mm).norm();
                expand_bounds(
                    min_pt,
                    max_pt,
                    Point2::new(center_mm.x - radius_mm, center_mm.y - radius_mm),
                );
                expand_bounds(
                    min_pt,
                    max_pt,
                    Point2::new(center_mm.x + radius_mm, center_mm.y + radius_mm),
                );
                out.push(PcbGraphic::Circle {
                    center_mm,
                    radius_mm,
                    width_mm,
                    layer,
                });
            }
        }
        "gr_arc" => {
            if let (Some(s), Some(m), Some(e)) = (
                node.find_child("start").and_then(parse_xy),
                node.find_child("mid").and_then(parse_xy),
                node.find_child("end").and_then(parse_xy),
            ) {
                let pts = tessellate_three_point_arc(
                    map_pt(s),
                    map_pt(m),
                    map_pt(e),
                    ARC_SEGMENTS,
                );
                for w in pts.windows(2) {
                    expand_bounds(min_pt, max_pt, w[0]);
                    expand_bounds(min_pt, max_pt, w[1]);
                    out.push(PcbGraphic::Line {
                        start_mm: w[0],
                        end_mm: w[1],
                        width_mm,
                        layer,
                    });
                }
            }
        }
        "gr_poly" => {
            if let Some(pts_node) = node.find_child("pts") {
                let mut points_mm = Vec::new();
                for child in pts_node.items().iter().skip(1) {
                    if child.head() == Some("xy") {
                        if let Some(p) = parse_xy(child) {
                            let wp = map_pt(p);
                            expand_bounds(min_pt, max_pt, wp);
                            points_mm.push(wp);
                        }
                    }
                }
                if points_mm.len() >= 3 {
                    out.push(PcbGraphic::Poly {
                        points_mm,
                        width_mm,
                        filled,
                        layer,
                    });
                }
            }
        }
        _ => {}
    }
}

fn parse_xy(node: &SExpr<'_>) -> Option<Point2<f32>> {
    let items = node.items();
    let x = items.get(1)?.as_f32()?;
    let y = items.get(2)?.as_f32()?;
    Some(Point2::new(x, y))
}

fn parse_at(node: &SExpr<'_>) -> Option<(f32, f32, f32)> {
    let items = node.items();
    let x = items.get(1)?.as_f32()?;
    let y = items.get(2)?.as_f32()?;
    let rot = items.get(3).and_then(SExpr::as_f32).unwrap_or(0.0);
    Some((x, y, rot))
}

fn parse_drill_diameter(node: &SExpr<'_>) -> Option<f32> {
    for item in node.items().iter().skip(1) {
        if let Some(val) = item.as_f32() {
            return Some(val);
        }
    }
    None
}

fn parse_width(node: &SExpr<'_>) -> Option<f32> {
    if let Some(w) = node
        .find_child("width")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_f32)
    {
        return Some(w);
    }
    // KiCad 7/8 `(stroke (width w) ...)`
    node.find_child("stroke")
        .and_then(|s| s.find_child("width"))
        .and_then(|w| w.items().get(1))
        .and_then(SExpr::as_f32)
}

fn parse_filled(node: &SExpr<'_>) -> bool {
    let Some(fill) = node.find_child("fill") else {
        return false;
    };
    matches!(
        fill.items().get(1).and_then(SExpr::as_str),
        Some("solid" | "yes")
    )
}

fn parse_layer_child(node: &SExpr<'_>) -> Option<PcbLayer> {
    let layer_name = node
        .find_child("layer")
        .and_then(|n| n.items().get(1))
        .and_then(SExpr::as_str)?;
    map_layer_name(layer_name)
}

fn map_layer_name(name: &str) -> Option<PcbLayer> {
    match name {
        "Edge.Cuts" => Some(PcbLayer::EdgeCuts),
        "F.Cu" => Some(PcbLayer::FrontCopper),
        "B.Cu" => Some(PcbLayer::BackCopper),
        "F.SilkS" | "F.Silkscreen" => Some(PcbLayer::FrontSilkscreen),
        "B.SilkS" | "B.Silkscreen" => Some(PcbLayer::BackSilkscreen),
        _ => None,
    }
}

fn expand_bounds(min_pt: &mut Point2<f32>, max_pt: &mut Point2<f32>, p: Point2<f32>) {
    min_pt.x = min_pt.x.min(p.x);
    min_pt.y = min_pt.y.min(p.y);
    max_pt.x = max_pt.x.max(p.x);
    max_pt.y = max_pt.y.max(p.y);
}

/// Tessellates a 3-point circular arc `(start, mid, end)` into `segments + 1` points.
fn tessellate_three_point_arc(
    start: Point2<f32>,
    mid: Point2<f32>,
    end: Point2<f32>,
    segments: usize,
) -> Vec<Point2<f32>> {
    let ax = f64::from(start.x);
    let ay = f64::from(start.y);
    let bx = f64::from(mid.x);
    let by = f64::from(mid.y);
    let cx = f64::from(end.x);
    let cy = f64::from(end.y);

    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d.abs() < 1e-8 {
        return vec![start, end];
    }

    let a2 = ax * ax + ay * ay;
    let b2 = bx * bx + by * by;
    let c2 = cx * cx + cy * cy;
    let ux = (a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d;
    let uy = (a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d;
    let r = ((ax - ux).powi(2) + (ay - uy).powi(2)).sqrt();

    let a_start = (ay - uy).atan2(ax - ux);
    let a_mid = (by - uy).atan2(bx - ux);
    let a_end = (cy - uy).atan2(cx - ux);

    let tau = std::f64::consts::TAU;
    let norm_ccw = |a: f64| -> f64 { (a - a_start).rem_euclid(tau) };
    let ccw_mid = norm_ccw(a_mid);
    let ccw_end = norm_ccw(a_end);

    let sweep = if ccw_mid <= ccw_end {
        ccw_end
    } else {
        ccw_end - tau
    };

    let n = segments.max(2);
    let mut pts = Vec::with_capacity(n + 1);
    for i in 0..=n {
        let t = (i as f64) / (n as f64);
        let ang = a_start + sweep * t;
        pts.push(Point2::new(
            (ux + r * ang.cos()) as f32,
            (uy + r * ang.sin()) as f32,
        ));
    }
    pts
}
