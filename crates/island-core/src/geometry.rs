//! SDF geometry in screen DIP. A level set of the specified rounded rectangle is the
//! Minkowski sum of its inner rectangle and an L-n ball (or an inset rectangle below -r).
use crate::{
    activity::Placement,
    view::{Rect, Size},
};

pub const TOP_MARGIN: f32 = 8.0;
pub const BLEED: f32 = 48.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Blob {
    pub width: f32,
    pub height: f32,
    pub radius: f32,
    pub exponent: f32,
}

impl Blob {
    /// Raw SDF used by the shader. Both coordinates are relative to the Blob center.
    pub fn sdf_distance(&self, x: f32, y: f32) -> f32 {
        if !x.is_finite() || !y.is_finite() {
            return f32::INFINITY;
        }
        let qx = x.abs() - (self.width * 0.5 - self.radius);
        let qy = y.abs() - (self.height * 0.5 - self.radius);
        let distance = if qx <= 0.0 || qy <= 0.0 {
            qx.max(qy)
        } else if self.exponent == 2.0 {
            qx.hypot(qy)
        } else {
            (qx.powf(self.exponent) + qy.powf(self.exponent)).powf(self.exponent.recip())
        };
        distance - self.radius
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}
impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
    pub fn distance(self, other: Self) -> f32 {
        (self.x - other.x).hypot(self.y - other.y)
    }
}
impl Rect {
    pub fn midpoint(self) -> Point {
        let (x, y) = self.center();
        Point::new(x, y)
    }
    pub fn around(center: Point, size: Size) -> Self {
        Self::new(
            center.x - size.width * 0.5,
            center.y - size.height * 0.5,
            size.width,
            size.height,
        )
    }
    pub fn outset(self, d: f32) -> Self {
        Self::new(
            self.x - d,
            self.y - d,
            self.width + 2. * d,
            self.height + 2. * d,
        )
    }
    pub fn union(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub monitor: Rect,
    pub work: Rect,
}
impl Viewport {
    pub fn dock(self) -> Point {
        Point::new(self.work.midpoint().x, self.work.y + TOP_MARGIN + 17.)
    }
    pub fn dock_limit(self) -> f32 {
        (self.work.width - 288.)
            .max(320.)
            .min((self.work.width - 64.).max(168.))
    }
    pub fn detached_limit(self) -> f32 {
        (self.work.width - 96.)
            .max(240.)
            .min((self.work.width - 16.).max(168.))
    }
    /// Minimum attraction zone while the Dock is Idle or hidden.
    pub fn dock_zone(self) -> Rect {
        Rect::around(self.dock(), Size::new(168., 34.)).outset(16.)
    }
    pub fn placement(self, p: Point) -> Placement {
        Placement::clamped(
            (p.x - self.work.x) / self.work.width.max(f32::MIN_POSITIVE),
            (p.y - self.work.y) / self.work.height.max(f32::MIN_POSITIVE),
        )
    }
    pub fn restore(self, p: Placement) -> Point {
        Point::new(
            self.work.x + self.work.width * p.fx.clamp(0., 1.),
            self.work.y + self.work.height * p.fy.clamp(0., 1.),
        )
    }

    pub fn attached_rect(self, anchor: Rect, cx: f32, size: Size, absorbed: bool) -> Rect {
        let overlap = 34.0f32.min(anchor.width).min(size.width);
        let x = (cx - size.width * 0.5)
            .clamp(anchor.x + overlap - size.width, anchor.right() - overlap);
        let below = anchor.bottom() + 6.;
        let y = if absorbed {
            anchor.y
        } else if below + size.height > self.work.bottom() - 8. {
            anchor.y - 6. - size.height
        } else {
            below
        };
        self.fit_rect(x, y, size)
    }

    pub(crate) fn fit_rect(self, x: f32, y: f32, size: Size) -> Rect {
        fn axis(start: f32, length: f32, size: f32, at: f32) -> f32 {
            if length >= size + 16. {
                at.clamp(start + 8., start + length - size - 8.)
            } else {
                start + (length - size) * 0.5
            }
        }
        Rect::new(
            axis(self.work.x, self.work.width, size.width, x),
            axis(self.work.y, self.work.height, size.height, y),
            size.width,
            size.height,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Contour {
    pub center: Point,
    pub blob: Blob,
}
impl Contour {
    pub fn new(rect: Rect, radius: f32, exponent: f32) -> Self {
        Self {
            center: rect.midpoint(),
            blob: Blob {
                width: rect.width,
                height: rect.height,
                radius: radius.clamp(0., 0.5 * rect.width.min(rect.height)),
                exponent,
            },
        }
    }
    pub fn rect(self) -> Rect {
        Rect::around(self.center, Size::new(self.blob.width, self.blob.height))
    }
    pub fn sdf(self, p: Point) -> f32 {
        self.blob
            .sdf_distance(p.x - self.center.x, p.y - self.center.y)
    }
    /// Greatest signed distance over an axis-aligned ink rectangle. The Blob
    /// is symmetric and its distance increases towards the outermost corner.
    pub(crate) fn ink_distance(self, ink: Rect) -> f32 {
        let dx = (ink.x - self.center.x)
            .abs()
            .max((ink.right() - self.center.x).abs());
        let dy = (ink.y - self.center.y)
            .abs()
            .max((ink.bottom() - self.center.y).abs());
        self.blob.sdf_distance(dx, dy)
    }
}

pub fn smooth_min(a: f32, b: f32, k: f32) -> f32 {
    let h = (k - (a - b).abs()).max(0.) / k.max(1e-4);
    a.min(b) - 0.25 * h * h * k.max(0.)
}
pub(crate) fn smoothstep(from: f32, to: f32, x: f32) -> f32 {
    let t = ((x - from) / (to - from)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}
pub fn k_meta(g: f32) -> f32 {
    14. * smoothstep(9.5, 6., g)
}
pub fn k_attach(g: f32) -> f32 {
    20. * smoothstep(-24., -8., g)
}
pub fn stretch(g: f32, connected: &mut bool) -> f32 {
    if *connected {
        *connected = g < 12.;
    } else {
        *connected = g <= 6.5;
    }
    if *connected {
        24. * smoothstep(-24., -8., g)
    } else {
        k_meta(g)
    }
}

/// 2 * min_p max(d_a(p), d_b(p)), including containment. For capsule pairs the
/// midpoint level follows directly from the distance between the two spine segments.
pub fn contour_gap(a: Contour, b: Contour) -> f32 {
    let dx = f64::from((a.center.x - b.center.x).abs());
    let dy = f64::from((a.center.y - b.center.y).abs());
    let shape = |s: Blob| {
        (
            f64::from(s.width) * 0.5,
            f64::from(s.height) * 0.5,
            f64::from(s.radius),
            f64::from(s.exponent),
        )
    };
    let (ax, ay, ar, an) = shape(a.blob);
    let (bx, by, br, bn) = shape(b.blob);
    let floor = -ax.min(ay).min(bx.min(by));
    let x = dx - (ax - ar + bx - br);
    let y = dy - (ay - ar + by - br);
    // Intersection of the two axis projections is sufficient when the inner
    // rectangles overlap on the other axis, even during deep containment.
    let projected = (dx - ax - bx).max(dy - ay - by).max(2. * floor);
    let inner = |half: f64, r: f64, t: f64| half - r + (r + t).min(0.);
    let t = projected * 0.5;
    if dx <= inner(ax, ar, t) + inner(bx, br, t) || dy <= inner(ay, ar, t) + inner(by, br, t) {
        return projected as f32;
    }
    if an == bn {
        let (x, y) = (x.max(0.), y.max(0.));
        let norm = if an == 2. {
            x.hypot(y)
        } else {
            (x.powf(an) + y.powf(an)).powf(1. / an)
        };
        let g = (norm - ar - br).max(2. * floor);
        if g * 0.5 >= -ar.min(br) {
            return g as f32;
        }
    }

    // At level t, intersect two inner rectangles dilated by balls of radii r+t.
    // For unlike exponents, the upper boundary of the sum is the maximum of
    // y_a(u)+y_b(x-u). Its derivative decreases monotonically on the feasible interval.
    let intersects = |t: f64| {
        let x = (dx - inner(ax, ar, t) - inner(bx, br, t)).max(0.);
        let y = (dy - inner(ay, ar, t) - inner(by, br, t)).max(0.);
        let (ra, rb) = ((ar + t).max(0.), (br + t).max(0.));
        if x > ra + rb || y > ra + rb {
            return false;
        }
        if x == 0. || y == 0. {
            return true;
        }
        let ordinate = |r: f64, n: f64, u: f64| {
            if r == 0. {
                0.
            } else {
                r * (1. - (u / r).powf(n)).max(0.).powf(1. / n)
            }
        };
        let mut lo = (x - rb).max(0.);
        let mut hi = x.min(ra);
        for _ in 0..40 {
            let u = (lo + hi) * 0.5;
            let a = ordinate(ra, an, u);
            let b = ordinate(rb, bn, x - u);
            if a + b >= y {
                return true;
            }
            if (u / a).powf(an - 1.) > ((x - u) / b).powf(bn - 1.) {
                hi = u;
            } else {
                lo = u;
            }
        }
        let u = (lo + hi) * 0.5;
        ordinate(ra, an, u) + ordinate(rb, bn, x - u) >= y
    };
    let mut lo = floor;
    let mut hi = dx.hypot(dy);
    for _ in 0..48 {
        let mid = (hi + lo) * 0.5;
        if intersects(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    (2. * hi) as f32
}

pub fn bucket_pixels(dip: f32, dpi_scale: f32) -> u32 {
    ((dip.max(0.) * dpi_scale).ceil() as u32)
        .div_ceil(64)
        .saturating_mul(64)
}
