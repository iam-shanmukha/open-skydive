//! Guide's drawings on X11, as the macOS overlay shows them: circles, arrows,
//! highlights and a pointer mark above every window, fading after a few seconds.
//!
//! One override-redirect window covers the screen. Its bounding region is the
//! drawings' outlines (the X Shape extension, so it needs no compositor and
//! works on any X server) and its input region is empty, so every click goes
//! through to the window below. Wayland has no such window for clients; it
//! gets no overlay, and the lines are acknowledged as no input.

use std::time::Duration;

use openskydive_client_core::backend::Shape;

/// How long a drawing stays on screen.
pub const FADE: Duration = Duration::from_secs(6);
/// Outline width in pixels.
pub const LINE_WIDTH: u32 = 6;
/// Orange-red: readable on light and dark windows.
pub const COLOR: u32 = 0x00FF_4F00;
const ARROW_HEAD: f64 = 26.0;
const ARROW_ANGLE: f64 = 0.5; // radians, about 29 degrees
const POINT_RING: f64 = 22.0;
const POINT_DOT: f64 = 6.0;
const MIN_RADIUS: f64 = 8.0;
const RECT_PAD: f64 = 4.0;

/// One piece of an outline, in root pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Piece {
    /// The ellipse inside the box `x y w h`; filled or as an outline.
    Ellipse {
        x: i16,
        y: i16,
        w: u16,
        h: u16,
        fill: bool,
    },
    Segment {
        x1: i16,
        y1: i16,
        x2: i16,
        y2: i16,
    },
    Rect {
        x: i16,
        y: i16,
        w: u16,
        h: u16,
    },
}

fn px(v: f64) -> i16 {
    v.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16
}

fn len(v: f64) -> u16 {
    v.round().clamp(1.0, u16::MAX as f64) as u16
}

fn ring(cx: f64, cy: f64, r: f64, fill: bool) -> Piece {
    Piece::Ellipse {
        x: px(cx - r),
        y: px(cy - r),
        w: len(2.0 * r),
        h: len(2.0 * r),
        fill,
    }
}

/// The outline pieces of one shape.
pub fn pieces(shape: &Shape) -> Vec<Piece> {
    match *shape {
        Shape::Circle { cx, cy, r } => vec![ring(cx, cy, r.max(MIN_RADIUS), false)],
        Shape::Rect { x, y, w, h } => vec![Piece::Rect {
            x: px(x - RECT_PAD),
            y: px(y - RECT_PAD),
            w: len(w + 2.0 * RECT_PAD),
            h: len(h + 2.0 * RECT_PAD),
        }],
        Shape::Point { x, y } => vec![ring(x, y, POINT_RING, false), ring(x, y, POINT_DOT, true)],
        Shape::Arrow { x1, y1, x2, y2 } => {
            let mut out = vec![Piece::Segment {
                x1: px(x1),
                y1: px(y1),
                x2: px(x2),
                y2: px(y2),
            }];
            let (dx, dy) = (x2 - x1, y2 - y1);
            if dx.hypot(dy) >= 1.0 {
                // The head: two strokes back from the tip, either side of the shaft.
                let back = dy.atan2(dx) + std::f64::consts::PI;
                for side in [-ARROW_ANGLE, ARROW_ANGLE] {
                    let a = back + side;
                    out.push(Piece::Segment {
                        x1: px(x2),
                        y1: px(y2),
                        x2: px(x2 + ARROW_HEAD * a.cos()),
                        y2: px(y2 + ARROW_HEAD * a.sin()),
                    });
                }
            }
            out
        }
    }
}

#[cfg(target_os = "linux")]
pub use x11::X11Overlay;

#[cfg(target_os = "linux")]
mod x11 {
    use std::time::Instant;

    use openskydive_client_core::backend::{Overlay, Shape};
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::shape::{self, ConnectionExt as _, SK, SO};
    use x11rb::protocol::xproto::{
        Arc, AtomEnum, CapStyle, ChangeGCAux, ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
        CreateWindowAux, EventMask, Gcontext, JoinStyle, PropMode, Rectangle, Segment, StackMode, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::{COLOR, FADE, LINE_WIDTH, Piece, pieces};

    fn e<E: std::fmt::Display>(err: E) -> String {
        format!("x11 overlay: {err}")
    }

    /// The drawing layer for one run; its window goes away with it.
    pub struct X11Overlay {
        conn: RustConnection,
        win: Window,
        mask: u32,
        gc: Gcontext,
        size: (u16, u16),
        shapes: Vec<(Shape, Instant)>,
        mapped: bool,
    }

    impl X11Overlay {
        pub fn new() -> Result<X11Overlay, String> {
            let (conn, screen) = RustConnection::connect(None).map_err(e)?;
            if conn
                .extension_information(shape::X11_EXTENSION_NAME)
                .map_err(e)?
                .is_none()
            {
                return Err("x11 overlay: the X server has no Shape extension".into());
            }
            let s = &conn.setup().roots[screen];
            let (root, size) = (s.root, (s.width_in_pixels, s.height_in_pixels));
            let win = conn.generate_id().map_err(e)?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                0,
                0,
                size.0,
                size.1,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .background_pixel(COLOR)
                    .event_mask(EventMask::NO_EVENT),
            )
            .map_err(e)?;
            conn.change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"OpenSkydive guide",
            )
            .map_err(e)?;
            conn.change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"openskydive-guide\0OpenSkydive\0",
            )
            .map_err(e)?;
            // Clicks and keys always reach the windows below.
            conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])
                .map_err(e)?;
            conn.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, win, 0, 0, &[])
                .map_err(e)?;
            let mask = conn.generate_id().map_err(e)?;
            conn.create_pixmap(1, mask, root, size.0, size.1).map_err(e)?;
            let gc = conn.generate_id().map_err(e)?;
            conn.create_gc(
                gc,
                mask,
                &CreateGCAux::new()
                    .foreground(1)
                    .background(0)
                    .line_width(LINE_WIDTH)
                    .cap_style(CapStyle::ROUND)
                    .join_style(JoinStyle::ROUND)
                    .graphics_exposures(0),
            )
            .map_err(e)?;
            conn.flush().map_err(e)?;
            Ok(X11Overlay {
                conn,
                win,
                mask,
                gc,
                size,
                shapes: Vec::new(),
                mapped: false,
            })
        }

        fn render(&mut self) -> Result<(), String> {
            let c = &self.conn;
            if self.shapes.is_empty() {
                if self.mapped {
                    c.unmap_window(self.win).map_err(e)?;
                    self.mapped = false;
                }
                return c.flush().map_err(e);
            }
            let all = Rectangle {
                x: 0,
                y: 0,
                width: self.size.0,
                height: self.size.1,
            };
            c.change_gc(self.gc, &ChangeGCAux::new().foreground(0)).map_err(e)?;
            c.poly_fill_rectangle(self.mask, self.gc, &[all]).map_err(e)?;
            c.change_gc(self.gc, &ChangeGCAux::new().foreground(1)).map_err(e)?;
            for piece in self.shapes.iter().flat_map(|(s, _)| pieces(s)) {
                match piece {
                    Piece::Ellipse { x, y, w, h, fill } => {
                        let arc = Arc {
                            x,
                            y,
                            width: w,
                            height: h,
                            angle1: 0,
                            angle2: 360 * 64,
                        };
                        if fill {
                            c.poly_fill_arc(self.mask, self.gc, &[arc]).map_err(e)?;
                        } else {
                            c.poly_arc(self.mask, self.gc, &[arc]).map_err(e)?;
                        }
                    }
                    Piece::Segment { x1, y1, x2, y2 } => {
                        c.poly_segment(self.mask, self.gc, &[Segment { x1, y1, x2, y2 }])
                            .map_err(e)?;
                    }
                    Piece::Rect { x, y, w, h } => {
                        let r = Rectangle {
                            x,
                            y,
                            width: w,
                            height: h,
                        };
                        c.poly_rectangle(self.mask, self.gc, &[r]).map_err(e)?;
                    }
                }
            }
            c.shape_mask(SO::SET, SK::BOUNDING, self.win, 0, 0, self.mask)
                .map_err(e)?;
            if !self.mapped {
                c.map_window(self.win).map_err(e)?;
                self.mapped = true;
            }
            // Stay above windows raised since the last drawing.
            c.configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
                .map_err(e)?;
            c.flush().map_err(e)
        }
    }

    impl Overlay for X11Overlay {
        fn show(&mut self, shape: Shape) -> Result<(), String> {
            self.shapes.push((shape, Instant::now()));
            self.render()
        }

        fn clear(&mut self) -> Result<(), String> {
            self.shapes.clear();
            self.render()
        }

        fn tick(&mut self) -> bool {
            let before = self.shapes.len();
            self.shapes.retain(|(_, at)| at.elapsed() < FADE);
            if self.shapes.len() != before {
                let _ = self.render();
            }
            !self.shapes.is_empty()
        }
    }

    impl Drop for X11Overlay {
        fn drop(&mut self) {
            let _ = self.conn.destroy_window(self.win);
            let _ = self.conn.free_pixmap(self.mask);
            let _ = self.conn.free_gc(self.gc);
            let _ = self.conn.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_arrow_has_a_shaft_and_a_head_at_its_tip() {
        let p = pieces(&Shape::Arrow {
            x1: 100.0,
            y1: 100.0,
            x2: 300.0,
            y2: 100.0,
        });
        assert_eq!(p.len(), 3);
        assert_eq!(
            p[0],
            Piece::Segment {
                x1: 100,
                y1: 100,
                x2: 300,
                y2: 100
            }
        );
        for head in &p[1..] {
            let Piece::Segment { x1, y1, x2, y2 } = *head else {
                panic!("{head:?}")
            };
            assert_eq!((x1, y1), (300, 100), "starts at the tip");
            assert!(x2 < 300 && x2 > 260, "points back along the shaft: {x2}");
            assert!((y2 - 100).abs() > 5, "spreads to both sides: {y2}");
        }
        let zero = pieces(&Shape::Arrow {
            x1: 5.0,
            y1: 5.0,
            x2: 5.0,
            y2: 5.0,
        });
        assert_eq!(zero.len(), 1, "no head without a direction");
    }

    #[test]
    fn circles_rects_and_points() {
        assert_eq!(
            pieces(&Shape::Circle {
                cx: 50.0,
                cy: 60.0,
                r: 20.0
            }),
            vec![Piece::Ellipse {
                x: 30,
                y: 40,
                w: 40,
                h: 40,
                fill: false
            }]
        );
        let tiny = pieces(&Shape::Circle {
            cx: 50.0,
            cy: 60.0,
            r: 1.0,
        });
        assert_eq!(
            tiny,
            vec![Piece::Ellipse {
                x: 42,
                y: 52,
                w: 16,
                h: 16,
                fill: false
            }]
        );
        assert_eq!(
            pieces(&Shape::Rect {
                x: 10.0,
                y: 20.0,
                w: 100.0,
                h: 30.0
            }),
            vec![Piece::Rect {
                x: 6,
                y: 16,
                w: 108,
                h: 38
            }]
        );
        let point = pieces(&Shape::Point { x: 200.0, y: 100.0 });
        assert_eq!(point.len(), 2);
        assert!(matches!(point[1], Piece::Ellipse { fill: true, .. }));
    }

    #[test]
    fn far_off_coordinates_are_clamped_not_wrapped() {
        let p = pieces(&Shape::Point { x: 1e9, y: -1e9 });
        let Piece::Ellipse { x, y, .. } = p[0] else { panic!() };
        assert_eq!((x, y), (i16::MAX, i16::MIN));
    }
}
