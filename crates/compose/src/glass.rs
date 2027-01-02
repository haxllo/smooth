//! A piece of glass: backdrop, tint, rim, shadow and content that all follow one shape.
//!
//! The shape is five numbers in one property set. The live lens and the compositor clip
//! share one spring sample. Other materials run their springs entirely in the compositor.
use crate::effect::Effect;
use crate::gfx::Gfx;
use crate::glass_ps::Frost;
use smooth_motion::{Animated, Spring};
use smooth_shapes::color::{Color, Palette};
use smooth_shapes::{rect, Rect};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Foundation::{IReference, PropertyValue, TimeSpan};
use windows::Graphics::Effects::IGraphicsEffectSource;
use windows::UI::Composition::*;
use windows_numerics::{Vector2, Vector3};

pub fn ui_color(c: Color) -> windows::UI::Color {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    windows::UI::Color { A: q(c.a), R: q(c.r), G: q(c.g), B: q(c.b) }
}
pub fn single(v: f32) -> Result<IReference<f32>> {
    PropertyValue::CreateSingle(v)?.cast()
}
pub fn span(d: Duration) -> TimeSpan {
    TimeSpan { Duration: (d.as_nanos() / 100) as i64 }
}

/// How the glass is made; shared by all pieces on one screen.
#[derive(Clone)]
pub enum Backdrop {
    /// What is behind the window, blurred live by the compositor.
    Live,
    /// The wallpaper, blurred once. Placed at the origin of the overlay.
    Wallpaper(CompositionBrush),
    Solid,
}

#[derive(Clone)]
pub struct GlassStyle {
    pub backdrop: Backdrop,
    pub lens: bool,
    pub bare: bool,
    scale: f32,
    /// None at all, if nobody wants one.
    shadow: Option<CompositionNineGridBrush>,
    shadow_strength: f32,
    shadow_reach: f32,
    /// How far it falls, and which way.
    shadow_drop: (f32, f32),
}

impl GlassStyle {
    pub fn plain(&self, bare: bool) -> Self {
        Self { lens: false, bare, ..self.clone() }
    }

    /// `round`: 1 for a shadow of round corners, 0 for one of square ones. `way`: where it falls, `(0, 1)` is down.
    pub fn new(gfx: &Rc<Gfx>, backdrop: Backdrop, scale: f32, (strength, round): (f32, f32), way: (f32, f32)) -> Result<GlassStyle> {
        let (reach, corner) = ((34.0 * scale).round(), (22.0 * scale * round).round());
        let make = || -> Result<CompositionNineGridBrush> {
            let inset = reach + corner;
            let n = (inset * 2.0) as u32 + 2;
            let px = shadow_pixels(n, reach, corner, strength);
            let layer = gfx.layer()?;
            layer.paint(n as f32, n as f32, 1.0, |p| p.raw(n, n, &px))?;
            layer.stretch()?;
            let nine = gfx.compositor.CreateNineGridBrush()?;
            nine.SetInsets(inset)?;
            nine.SetSource(layer.brush())?;
            Ok(nine)
        };
        let shadow = if strength > 0.0 { Some(make()?) } else { None };
        let drop = (reach * 0.18).round();
        Ok(GlassStyle { lens: false, bare: false, scale, backdrop, shadow, shadow_strength: strength, shadow_reach: reach, shadow_drop: (way.0 * drop, way.1 * drop) })
    }
}

fn shadow_pixels(n: u32, reach: f32, corner: f32, strength: f32) -> Vec<u8> {
    let half = n as f32 / 2.0;
    let edge = half - reach;
    let mut out = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (px, py) = ((x as f32 + 0.5 - half).abs(), (y as f32 + 0.5 - half).abs());
            let (qx, qy) = (px - edge + corner, py - edge + corner);
            let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - corner;
            // A wide soft fall-off plus a tight contact shadow.
            let soft = (1.0 - (d / reach + 0.12).clamp(0.0, 1.0)).powi(3) * 0.62;
            let tight = (1.0 - (d / (reach * 0.22)).clamp(0.0, 1.0)).powi(2) * 0.30;
            let a = ((soft + tight) * strength).clamp(0.0, 1.0);
            out.extend_from_slice(&[0, 0, 0, (a * 255.0).round() as u8]);
        }
    }
    out
}

/// Where a piece of glass is, in physical pixels of its overlay. `ax`/`ay` say which point of it
/// stays put while it grows: `(0.5, 1.0)` is the middle of the bottom edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub rect: Rect,
    pub radius: f32,
}

pub struct Glass {
    gfx: Rc<Gfx>,
    pub root: ContainerVisual,
    props: CompositionPropertySet,
    backdrop: SpriteVisual,
    tint: SpriteVisual,
    /// Hardly a trace of white, and only while the glass is drawn anew.
    veil: SpriteVisual,
    shadow: SpriteVisual,
    rim: ShapeVisual,
    /// Clipped to the shape; its origin is the overlay's origin.
    pub content: ContainerVisual,
    /// Not clipped; its origin is the overlay's origin too.
    pub above: ContainerVisual,
    anchor: Cell<(f32, f32)>,
    values: RefCell<[Animated; 5]>,
    visible: Cell<bool>,
    pressed: Cell<bool>,
    bare: Cell<bool>,
    lifted: Cell<(f32, f32)>,
    lens: Cell<bool>,
    moving: Cell<bool>,
    transition: Cell<Option<Transition>>,
    /// Blurs what other glass of the same window shows underneath.
    frost: Option<Overlap>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum OverlapKind {
    Menu,
    Tooltip,
    Folder,
}

struct Overlap {
    visual: SpriteVisual,
    kind: OverlapKind,
}

impl Overlap {
    fn popup(&self) -> bool {
        matches!(self.kind, OverlapKind::Menu | OverlapKind::Tooltip)
    }

    fn style(&self, c: &Compositor, s: &GlassStyle) -> Result<()> {
        let sigma = match () {
            _ if s.bare => None,
            _ if s.lens => self.popup().then_some(16.0 * s.scale),
            _ if self.kind != OverlapKind::Tooltip && matches!(s.backdrop, Backdrop::Live) => Some(s.shadow_reach * 0.6),
            _ => None,
        };
        if let Some(sigma) = sigma {
            // Sample only lower visuals in Smooth's content window. The lens
            // handles other apps, and the popup's labels are above this.
            let src = CompositionEffectSourceParameter::Create(h!("below"))?;
            let brush = c.CreateEffectFactory(&Effect::blur(src.cast::<IGraphicsEffectSource>()?, sigma))?.CreateBrush()?;
            brush.SetSourceParameter(h!("below"), &c.CreateBackdropBrush()?)?;
            self.visual.SetBrush(&brush)?;
        }
        self.visual.SetIsVisible(sigma.is_some())
    }
}

const NAMES: [&HSTRING; 5] = [h!("px"), h!("py"), h!("w"), h!("h"), h!("r")];

/// Mirror the root visual's opacity and scale, including interruptions.
#[derive(Clone, Copy)]
struct Transition {
    start: Instant,
    time: Duration,
    pivot: (f32, f32),
    from: (f32, f32),
    to: (f32, f32),
    smooth_exit: bool,
}

impl Transition {
    fn at(self, now: Instant) -> (f32, f32) {
        let elapsed = now.saturating_duration_since(self.start);
        if elapsed >= self.time {
            return self.to;
        }
        let t = elapsed.as_secs_f32() / self.time.as_secs_f32();
        let t = if self.smooth_exit { t * t * (3.0 - 2.0 * t) } else { ease_out(t) };
        let mix = |a: f32, b: f32| a + (b - a) * t;
        (mix(self.from.0, self.to.0), mix(self.from.1, self.to.1))
    }
}

impl Glass {
    pub fn new(gfx: &Rc<Gfx>, overlay: (f32, f32)) -> Result<Glass> {
        let c = &gfx.compositor;
        let props = c.CreatePropertySet()?;
        for n in NAMES.iter().chain(&[h!("ax"), h!("ay")]) {
            props.InsertScalar(n, 0.0)?;
        }
        let expr = |e: &HSTRING| -> Result<ExpressionAnimation> {
            let x = c.CreateExpressionAnimationWithExpression(e)?;
            x.SetReferenceParameter(h!("g"), &props)?;
            Ok(x)
        };
        const POS: &str = "Vector2(g.px - g.w * g.ax, g.py - g.h * g.ay)";
        let pos2 = expr(&HSTRING::from(POS))?;
        let pos3 = expr(&HSTRING::from("Vector3(g.px - g.w * g.ax, g.py - g.h * g.ay, 0)"))?;
        let size = expr(h!("Vector2(g.w, g.h)"))?;
        let radius = expr(h!("Vector2(Min(g.r, Min(g.w, g.h) / 2), Min(g.r, Min(g.w, g.h) / 2))"))?;

        let geo = c.CreateRoundedRectangleGeometry()?;
        geo.StartAnimation(h!("Offset"), &pos2)?;
        geo.StartAnimation(h!("Size"), &size)?;
        geo.StartAnimation(h!("CornerRadius"), &radius)?;

        let root = c.CreateContainerVisual()?;
        let shadow = c.CreateSpriteVisual()?;
        let body = c.CreateContainerVisual()?;
        body.SetSize(Vector2 { X: overlay.0, Y: overlay.1 })?;
        body.SetClip(&c.CreateGeometricClipWithGeometry(&geo)?)?;
        let (backdrop, tint, veil) = (c.CreateSpriteVisual()?, c.CreateSpriteVisual()?, c.CreateSpriteVisual()?);
        veil.SetBrush(&c.CreateColorBrushWithColor(windows::UI::Color { A: 1, R: 255, G: 255, B: 255 })?)?;
        veil.SetOpacity(0.0)?;
        for v in [&backdrop, &tint, &veil] {
            v.StartAnimation(h!("Offset"), &pos3)?;
            v.StartAnimation(h!("Size"), &size)?;
            body.Children()?.InsertAtTop(v)?;
        }
        let content = c.CreateContainerVisual()?;
        body.Children()?.InsertAtTop(&content)?;
        let above = c.CreateContainerVisual()?;

        let rim = c.CreateShapeVisual()?;
        rim.SetSize(Vector2 { X: overlay.0, Y: overlay.1 })?;
        let line = c.CreateRoundedRectangleGeometry()?;
        line.StartAnimation(h!("Offset"), &expr(h!("Vector2(g.px - g.w * g.ax + 0.5, g.py - g.h * g.ay + 0.5)"))?)?;
        line.StartAnimation(h!("Size"), &expr(h!("Vector2(Max(g.w - 1, 0), Max(g.h - 1, 0))"))?)?;
        line.StartAnimation(h!("CornerRadius"), &expr(h!("Vector2(Max(Min(g.r, Min(g.w, g.h) / 2) - 0.5, 0), Max(Min(g.r, Min(g.w, g.h) / 2) - 0.5, 0))"))?)?;
        let shape = c.CreateSpriteShapeWithGeometry(&line)?;
        shape.SetStrokeThickness(1.0)?;
        rim.Shapes()?.Append(&shape)?;

        let kids = root.Children()?;
        kids.InsertAtTop(&shadow)?;
        kids.InsertAtTop(&body)?;
        kids.InsertAtTop(&rim)?;
        kids.InsertAtTop(&above)?;
        root.SetIsVisible(false)?;
        Ok(Glass {
            gfx: gfx.clone(),
            root,
            props,
            backdrop,
            tint,
            veil,
            shadow,
            rim,
            content,
            above,
            anchor: Cell::new((0.0, 0.0)),
            values: RefCell::new([Animated::new(0.0); 5]),
            visible: Cell::new(false),
            pressed: Cell::new(false),
            bare: Cell::new(false),
            lifted: Cell::new((0.0, 0.0)),
            lens: Cell::new(false),
            moving: Cell::new(false),
            transition: Cell::new(None),
            frost: None,
        })
    }

    /// For glass that lies on other glass. The live backdrop only knows what is behind the window, so
    /// without this the text underneath would shine through. Call it before `style`.
    pub fn over(&mut self, kind: OverlapKind) -> Result<()> {
        let v = self.gfx.compositor.CreateSpriteVisual()?;
        v.StartAnimation(h!("Offset"), &self.expr(h!("Vector3(g.px - g.w * g.ax, g.py - g.h * g.ay, 0)"))?)?;
        v.StartAnimation(h!("Size"), &self.expr(h!("Vector2(g.w, g.h)"))?)?;
        self.backdrop.Parent()?.Children()?.InsertAbove(&v, &self.backdrop)?;
        self.frost = Some(Overlap { visual: v, kind });
        Ok(())
    }

    fn lens_popup(&self, s: &GlassStyle) -> bool {
        s.lens && !s.bare && self.frost.as_ref().is_some_and(Overlap::popup)
    }

    /// Keep the popup's desktop blur and shadow in the same pass as the lens.
    /// The compositor's filled shadow would also darken the translucent body.
    pub fn popup_frost(&self, s: &GlassStyle) -> Option<Frost> {
        self.lens_popup(s).then(|| Frost::popup(s.shadow_drop, s.shadow_strength, s.shadow_reach))
    }

    /// A formula in which `g` is the shape.
    fn expr(&self, e: &HSTRING) -> Result<ExpressionAnimation> {
        let x = self.gfx.compositor.CreateExpressionAnimationWithExpression(e)?;
        x.SetReferenceParameter(h!("g"), &self.props)?;
        Ok(x)
    }

    pub fn style(&self, s: &GlassStyle, p: &Palette) -> Result<()> {
        if self.lens.replace(s.lens) != s.lens {
            // The two drivers must never write to the same property at once.
            self.moving.set(false);
            for (a, name) in self.values.borrow_mut().iter_mut().zip(NAMES) {
                self.props.StopAnimation(name)?;
                a.set(a.target());
                self.props.InsertScalar(name, a.target())?;
            }
        }
        let c = &self.gfx.compositor;
        if let Some(frost) = &self.frost {
            frost.style(c, s)?;
        }
        if s.lens || s.bare {
            // The lens supplies the backdrop, tint and outside shadow. Draw a
            // continuous hairline above the blur, independent of the glints.
            self.backdrop.SetIsVisible(false)?;
            self.tint.SetIsVisible(false)?;
            self.shadow.SetIsVisible(false)?;
            let popup = self.lens_popup(s);
            self.rim.SetIsVisible(popup)?;
            if popup {
                let line = self.rim.Shapes()?.GetAt(0)?.cast::<CompositionSpriteShape>()?;
                line.SetStrokeThickness(1.0)?;
                line.SetStrokeBrush(&c.CreateColorBrushWithColor(ui_color(p.rim.0.mix(p.rim.1, 0.35)))?)?;
            }
            return Ok(());
        }
        self.backdrop.SetIsVisible(true)?;
        self.tint.SetIsVisible(true)?;
        self.shadow.SetIsVisible(true)?;
        self.rim.SetIsVisible(true)?;
        match &s.backdrop {
            Backdrop::Live => {
                if let Ok(behind) = c.CreateHostBackdropBrush() {
                    // Raw blur washes colours out; put some life back.
                    let src = CompositionEffectSourceParameter::Create(h!("behind"))?;
                    let fx = Effect::saturation(src.cast::<IGraphicsEffectSource>()?, if p.dark { 1.55 } else { 1.35 });
                    let brush = c.CreateEffectFactory(&fx)?.CreateBrush()?;
                    brush.SetSourceParameter(h!("behind"), &behind)?;
                    self.backdrop.SetBrush(&brush)?;
                } else {
                    self.backdrop.SetBrush(&c.CreateColorBrushWithColor(ui_color(p.solid))?)?;
                }
            }
            Backdrop::Wallpaper(b) => self.backdrop.SetBrush(b)?,
            Backdrop::Solid => self.backdrop.SetBrush(&c.CreateColorBrushWithColor(ui_color(p.solid))?)?,
        }
        // The wallpaper is drawn as if the sprite were the whole screen.
        let expr = |e: &HSTRING| self.expr(e);
        if let Backdrop::Wallpaper(_) = s.backdrop {
            self.backdrop.StopAnimation(h!("Offset"))?;
            self.backdrop.StopAnimation(h!("Size"))?;
            self.backdrop.SetOffset(Vector3::default())?;
            self.backdrop.SetSize(self.rim.Size()?)?;
        } else {
            self.backdrop.StartAnimation(h!("Offset"), &expr(h!("Vector3(g.px - g.w * g.ax, g.py - g.h * g.ay, 0)"))?)?;
            self.backdrop.StartAnimation(h!("Size"), &expr(h!("Vector2(g.w, g.h)"))?)?;
        }
        let tint = c.CreateLinearGradientBrush()?;
        tint.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
        tint.SetEndPoint(Vector2 { X: 0.0, Y: 1.0 })?;
        tint.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, ui_color(p.tint.0))?)?;
        tint.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, ui_color(p.tint.1))?)?;
        self.tint.SetBrush(&tint)?;

        let rim = c.CreateLinearGradientBrush()?;
        rim.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
        // Light comes from the top left on the glass theme, so its rim runs corner to corner.
        rim.SetEndPoint(if p.glass { Vector2 { X: 1.0, Y: 1.0 } } else { Vector2 { X: 0.0, Y: 1.0 } })?;
        rim.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, ui_color(p.rim.0))?)?;
        rim.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, ui_color(p.rim.1))?)?;
        let line = self.rim.Shapes()?.GetAt(0)?.cast::<CompositionSpriteShape>()?;
        line.SetStrokeBrush(&rim)?;
        line.SetStrokeThickness(if p.edge.is_some() { 2.0 } else { 1.0 })?;

        let Some(shadow) = &s.shadow else { return self.shadow.SetBrush(None::<&CompositionBrush>) };
        self.shadow.SetBrush(shadow)?;
        let (r, (dx, dy)) = (s.shadow_reach, s.shadow_drop);
        self.shadow.StartAnimation(h!("Offset"), &expr(&HSTRING::from(format!("Vector3(g.px - g.w * g.ax - {}, g.py - g.h * g.ay - {}, 0)", r - dx, r - dy)))?)?;
        self.shadow.StartAnimation(h!("Size"), &expr(&HSTRING::from(format!("Vector2(g.w + {}, g.h + {})", r * 2.0, r * 2.0)))?)
    }

    pub fn resize_overlay(&self, w: f32, h: f32) -> Result<()> {
        let s = Vector2 { X: w, Y: h };
        self.rim.SetSize(s)?;
        self.content.Parent()?.cast::<Visual>()?.SetSize(s)
    }

    /// Tie content of size `w`×`h` to the resting point: while the glass grows from its bottom
    /// edge the content stays on that edge and is only uncovered.
    pub fn pin(&self, v: &ContainerVisual, w: f32, h: f32) -> Result<()> {
        v.SetSize(Vector2 { X: w, Y: h })?;
        let x = self.gfx.compositor.CreateExpressionAnimationWithExpression(&HSTRING::from(format!("Vector3(g.px - {w} * g.ax, g.py - {h} * g.ay, 0)")))?;
        x.SetReferenceParameter(h!("g"), &self.props)?;
        v.StartAnimation(h!("Offset"), &x)
    }

    fn numbers(&self, s: Shape) -> [f32; 5] {
        let (ax, ay) = self.anchor.get();
        [s.rect.x + s.rect.w * ax, s.rect.y + s.rect.h * ay, s.rect.w, s.rect.h, s.radius]
    }

    /// Change the resting point without moving anything.
    pub fn set_anchor(&self, ax: f32, ay: f32) -> Result<()> {
        if self.anchor.get() == (ax, ay) {
            return Ok(());
        }
        let now = Instant::now();
        let shape = self.raw_shape(now);
        self.anchor.set((ax, ay));
        self.props.InsertScalar(h!("ax"), ax)?;
        self.props.InsertScalar(h!("ay"), ay)?;
        self.move_to(shape, None)
    }

    /// Head for a shape. `None` jumps there.
    pub fn move_to(&self, s: Shape, spring: Option<Spring>) -> Result<()> {
        let now = Instant::now();
        let target = self.numbers(s);
        let mut vals = self.values.borrow_mut();
        for (i, a) in vals.iter_mut().enumerate() {
            if a.target() == target[i] && (spring.is_some() || a.settled(now)) {
                continue;
            }
            if self.lens.get() {
                a.go(now, target[i], spring);
                self.props.InsertScalar(NAMES[i], a.value(now))?;
                if !a.settled(now) {
                    self.moving.set(true);
                }
            } else {
                drive(&self.gfx.compositor, &self.props, NAMES[i], a, target[i], spring, now)?;
            }
        }
        Ok(())
    }
    /// Put what has arrived where it belongs once more. A spring that runs while the screen is off can get
    /// stuck on its way, and nothing tells.
    pub fn settle(&self) -> Result<()> {
        let now = Instant::now();
        if self.lens.get() {
            self.moving.set(true);
            return self.sync_lens(now);
        }
        for (a, name) in self.values.borrow_mut().iter_mut().zip(NAMES) {
            if a.settled(now) {
                let to = a.target();
                drive(&self.gfx.compositor, &self.props, name, a, to, None, now)?;
            }
        }
        Ok(())
    }
    /// Update only the clip and the pinned content position, with exactly the time
    /// used to draw this frame of refraction. Nothing is repainted or laid out here.
    pub fn sync_lens(&self, now: Instant) -> Result<()> {
        if self.moving.get() {
            for (a, name) in self.values.borrow().iter().zip(NAMES) {
                self.props.InsertScalar(name, a.value(now))?;
            }
            self.moving.set(!self.settled(now));
        }
        Ok(())
    }
    pub fn animating(&self, now: Instant) -> bool {
        self.moving.get() || self.transition.get().is_some_and(|t| now < t.start + t.time)
    }
    /// Where it is on screen right now, following a running `pop_in`/`pop_out` zoom the way
    /// the content's root visual does: the pane the lens draws must not pop in ahead of it.
    pub fn shape(&self, now: Instant) -> Shape {
        let s = self.raw_shape(now);
        let Some(transition) = self.transition.get() else { return s };
        let (cx, cy) = transition.pivot;
        let zoom = transition.at(now).1;
        if zoom == 1.0 {
            return s;
        }
        let r = &s.rect;
        Shape { rect: rect(cx + (r.x - cx) * zoom, cy + (r.y - cy) * zoom, r.w * zoom, r.h * zoom), radius: s.radius * zoom }
    }
    fn raw_shape(&self, now: Instant) -> Shape {
        let v = self.values.borrow();
        let [px, py, w, h, radius] = [0, 1, 2, 3, 4].map(|i| v[i].value(now));
        let (ax, ay) = self.anchor.get();
        Shape { rect: rect(px - w * ax, py - h * ay, w, h), radius }
    }
    /// Opacity of the pane right now: `pop_in` fades up, `pop_out` fades down, else 1.
    pub fn fade(&self, now: Instant) -> f32 {
        self.transition.get().map_or(1.0, |t| t.at(now).0)
    }
    /// Same scale as the content root during a pop-in or pop-out.
    pub fn content_scale(&self, now: Instant) -> f32 {
        self.transition.get().map_or(1.0, |t| t.at(now).1)
    }
    pub fn target(&self) -> Shape {
        let v = self.values.borrow();
        let [px, py, w, h, r] = [0, 1, 2, 3, 4].map(|i| v[i].target());
        let (ax, ay) = self.anchor.get();
        Shape { rect: rect(px - w * ax, py - h * ay, w, h), radius: r }
    }
    /// How long until nothing of it is more than a pixel from where it belongs.
    pub fn left(&self, now: Instant) -> Duration {
        self.values.borrow().iter().map(|v| v.left(now, 1.0)).max().unwrap_or_default()
    }
    pub fn settled(&self, now: Instant) -> bool {
        self.values.borrow().iter().all(|v| v.settled(now))
    }
    pub fn visible(&self) -> bool {
        self.visible.get()
    }
    pub fn show(&self) -> Result<()> {
        self.visible.set(true);
        self.transition.set(None);
        self.root.SetIsVisible(true)?;
        fade(&self.root, None, 1.0, Duration::ZERO, Duration::ZERO)?;
        scale(&self.root, None, 1.0, None, Duration::ZERO)
    }
    pub fn hide(&self) -> Result<()> {
        self.visible.set(false);
        self.transition.set(None);
        self.root.SetIsVisible(false)
    }
    /// Have all of it drawn again for a moment. Windows keeps the blur it has until something in front of
    /// it changes, even one that was made while other glass was open.
    pub fn freshen(&self) -> Result<()> {
        fade(&self.veil, Some(1.0), 0.0, Duration::from_millis(1500), Duration::ZERO)
    }
    pub fn on_band(&self) -> bool {
        self.bare.get()
    }
    /// Only what is in it can be seen, because it lies on glass that is there for several.
    pub fn bare(&self, on: bool, time: Duration) -> Result<()> {
        if self.bare.replace(on) == on {
            return Ok(());
        }
        let parts: [Visual; 4] = [self.shadow.cast()?, self.backdrop.cast()?, self.tint.cast()?, self.rim.cast()?];
        parts.iter().try_for_each(|v| fade(v, None, if on { 0.0 } else { 1.0 }, time, Duration::ZERO))
    }
    /// It ends where windows begin, so it throws no shadow on them.
    pub fn flat(&self) -> Result<()> {
        self.shadow.SetIsVisible(false)
    }
    /// Give way a little under the finger.
    pub fn press(&self, down: bool, on: Option<Spring>) -> Result<()> {
        if self.pressed.replace(down) == down {
            return Ok(());
        }
        let r = self.target().rect;
        self.root.SetCenterPoint(Vector3 { X: r.cx(), Y: r.cy(), Z: 0.0 })?;
        scale(&self.root, None, if down { 0.955 } else { 1.0 }, on, Duration::ZERO)
    }
    /// Rise towards the pointer by so many pixels; none to lie down again.
    pub fn lift(&self, by: (f32, f32), on: Option<Spring>) -> Result<()> {
        let was = self.lifted.replace(by);
        if was.0 != by.0 {
            go(&self.root, h!("Offset.X"), None, by.0, on, Duration::ZERO)?;
        }
        if was.1 != by.1 {
            go(&self.root, h!("Offset.Y"), None, by.1, on, Duration::ZERO)?;
        }
        Ok(())
    }
    /// The point that stays while the glass grows, for expressions about it.
    pub(crate) fn rest(&self, v: &Visual) -> Result<()> {
        let x = self.gfx.compositor.CreateExpressionAnimationWithExpression(h!("Vector3(g.px, g.py, 0)"))?;
        x.SetReferenceParameter(h!("g"), &self.props)?;
        v.StartAnimation(h!("CenterPoint"), &x)
    }
    pub fn anchor(&self) -> (f32, f32) {
        self.anchor.get()
    }
    /// Fade and scale in from the point nearest its owner.
    pub fn pop_in(&self, from: (f32, f32), time: Duration) -> Result<()> {
        self.show()?;
        if time.is_zero() {
            return Ok(());
        }
        self.root.SetCenterPoint(Vector3 { X: from.0, Y: from.1, Z: 0.0 })?;
        self.transition.set(Some(Transition { start: Instant::now(), time, pivot: from, from: (0.0, 0.93), to: (1.0, 1.0), smooth_exit: false }));
        fade(&self.root, Some(0.0), 1.0, time, Duration::ZERO)?;
        zoom(&self.root, Some(0.93), 1.0, time)
    }
    pub fn pop_out(&self, time: Duration) -> Result<()> {
        if time.is_zero() || !self.visible() {
            return self.hide();
        }
        let now = Instant::now();
        let current = self.transition.get();
        let pivot = current.map_or_else(|| self.raw_shape(now).rect.center_point(), |t| t.pivot);
        let from = current.map_or((1.0, 1.0), |t| t.at(now));
        self.root.SetCenterPoint(Vector3 { X: pivot.0, Y: pivot.1, Z: 0.0 })?;
        self.visible.set(false);
        let smooth_exit = self.lens.get();
        self.transition.set(Some(Transition { start: now, time, pivot, from, to: (0.0, 0.96), smooth_exit }));
        let curve = if smooth_exit { ease_both } else { ease };
        fade_by(curve, &self.root, Some(from.0), 0.0, time, Duration::ZERO)?;
        zoom_by(curve, &self.root, Some(from.1), 0.96, time)
    }
    /// Appear in place. On its way out it turns around where it is.
    pub fn fade_in(&self, time: Duration) -> Result<()> {
        let now = Instant::now();
        let from = if self.leaving() { self.fade(now) } else { 0.0 };
        self.visible.set(true);
        self.transition.set(Some(Transition { start: now, time, pivot: (0.0, 0.0), from: (from, 1.0), to: (1.0, 1.0), smooth_exit: false }));
        self.root.SetIsVisible(true)?;
        fade(&self.root, Some(from), 1.0, time, Duration::ZERO)
    }
    pub fn fade_out(&self, time: Duration) -> Result<()> {
        let now = Instant::now();
        let from = self.fade(now);
        self.visible.set(false);
        self.transition.set(Some(Transition { start: now, time, pivot: (0.0, 0.0), from: (from, 1.0), to: (0.0, 1.0), smooth_exit: false }));
        fade(&self.root, Some(from), 0.0, time, Duration::ZERO)
    }
    /// On its way out, but still to be seen.
    pub fn leaving(&self) -> bool {
        !self.visible() && self.transition.get().is_some()
    }
    /// Finish a `pop_out`. Returns when to call again.
    pub fn tick(&self, now: Instant) -> Result<Option<Instant>> {
        match self.transition.get().filter(|_| !self.visible()).map(|t| t.start + t.time) {
            Some(t) if now >= t => self.hide().map(|_| None),
            other => Ok(other),
        }
    }
}

/// Run one number on a spring in the compositor, starting from where it is and how fast it moves.
pub fn drive(c: &Compositor, props: &CompositionPropertySet, name: &HSTRING, a: &mut Animated, target: f32, spring: Option<Spring>, now: Instant) -> Result<()> {
    let from = a.value(now);
    let v = a.go(now, target, spring);
    match spring {
        Some(s) if !a.settled(now) => {
            let x = c.CreateSpringScalarAnimation()?;
            x.SetDampingRatio(s.zeta)?;
            x.SetPeriod(span(s.period()))?;
            x.SetInitialValue(&single(from)?)?;
            x.SetInitialVelocity(v)?;
            x.SetFinalValue(&single(target)?)?;
            props.StartAnimation(name, &x)
        }
        _ => {
            props.InsertScalar(name, target)?;
            put(props, name, target)
        }
    }
}

pub fn fade(v: &impl Interface, from: Option<f32>, to: f32, time: Duration, delay: Duration) -> Result<()> {
    fade_by(ease, v, from, to, time, delay)
}
/// Stays in sight for most of the time, for what should be seen leaving.
pub fn fade_late(v: &impl Interface, to: f32, time: Duration, delay: Duration) -> Result<()> {
    fade_by(|c| c.CreateCubicBezierEasingFunction(Vector2 { X: 0.4, Y: 0.0 }, Vector2 { X: 0.85, Y: 1.0 }), v, None, to, time, delay)
}
fn fade_by(ease: impl Fn(&Compositor) -> Result<CubicBezierEasingFunction>, v: &impl Interface, from: Option<f32>, to: f32, time: Duration, delay: Duration) -> Result<()> {
    let v: Visual = v.cast()?;
    if time.is_zero() {
        v.SetOpacity(to)?;
        return put(&v, h!("Opacity"), to);
    }
    let c = v.Compositor()?;
    let a = c.CreateScalarKeyFrameAnimation()?;
    if let Some(f) = from {
        a.InsertKeyFrame(0.0, f)?;
    }
    a.InsertKeyFrameWithEasingFunction(1.0, to, &ease(&c)?)?;
    a.SetDuration(span(time))?;
    if !delay.is_zero() {
        a.SetDelayTime(span(delay))?;
        a.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay)?;
    }
    v.StartAnimation(h!("Opacity"), &a)
}

/// Both sides of a visual's size, each animated on its own: other movements touch only one of them.
const SIDES: [&HSTRING; 2] = [h!("Scale.X"), h!("Scale.Y")];

pub fn zoom(v: &impl Interface, from: Option<f32>, to: f32, time: Duration) -> Result<()> {
    zoom_by(ease, v, from, to, time)
}
fn zoom_by(ease: impl Fn(&Compositor) -> Result<CubicBezierEasingFunction>, v: &impl Interface, from: Option<f32>, to: f32, time: Duration) -> Result<()> {
    let v: Visual = v.cast()?;
    let c = v.Compositor()?;
    let a = c.CreateScalarKeyFrameAnimation()?;
    if let Some(f) = from {
        a.InsertKeyFrame(0.0, f)?;
    }
    a.InsertKeyFrameWithEasingFunction(1.0, to, &ease(&c)?)?;
    a.SetDuration(span(time.max(Duration::from_millis(1))))?;
    SIDES.iter().try_for_each(|n| v.StartAnimation(n, &a))
}

/// Set one number of something that may be moving, at once. An animation surely takes the place of
/// the one before. A value set after stopping that one can get lost, because the compositor skips
/// what it believes to be there already and does not know where the animation has got to.
pub fn put(o: &impl Interface, name: &HSTRING, v: f32) -> Result<()> {
    let o: CompositionObject = o.cast()?;
    let a = o.Compositor()?.CreateScalarKeyFrameAnimation()?;
    a.InsertKeyFrame(0.0, v)?;
    a.InsertKeyFrame(1.0, v)?;
    a.SetDuration(span(Duration::from_millis(1)))?;
    o.StartAnimation(name, &a)
}

/// Send one number of something to a value: on a spring that starts from where it is, as fast as it
/// moves, or from `from`; without a spring at once. It sets out `after` a while.
pub fn go(o: &impl Interface, name: &HSTRING, from: Option<f32>, to: f32, on: Option<Spring>, after: Duration) -> Result<()> {
    go_at(o, name, from, to, on, after, None)
}
/// The same with a speed of its own to set out with.
pub fn go_at(o: &impl Interface, name: &HSTRING, from: Option<f32>, to: f32, on: Option<Spring>, after: Duration, speed: Option<f32>) -> Result<()> {
    let o: CompositionObject = o.cast()?;
    let c = o.Compositor()?;
    // A spring without a way to go would not even start, and leave everything as it is.
    let Some(s) = on.filter(|_| from != Some(to)) else {
        return put(&o, name, to);
    };
    let a = c.CreateSpringScalarAnimation()?;
    a.SetDampingRatio(s.zeta)?;
    a.SetPeriod(span(s.period()))?;
    a.SetFinalValue(&single(to)?)?;
    if let Some(f) = from {
        a.SetInitialValue(&single(f)?)?;
    }
    if let Some(v) = speed {
        a.SetInitialVelocity(v)?;
    }
    if !after.is_zero() {
        a.SetDelayTime(span(after))?;
        a.SetDelayBehavior(AnimationDelayBehavior::SetInitialValueBeforeDelay)?;
    }
    o.StartAnimation(name, &a)
}
pub fn scale(v: &impl Interface, from: Option<f32>, to: f32, on: Option<Spring>, after: Duration) -> Result<()> {
    SIDES.iter().try_for_each(|n| go(v, n, from, to, on, after))
}

/// Quick start, long soft landing.
pub fn ease(c: &Compositor) -> Result<CubicBezierEasingFunction> {
    c.CreateCubicBezierEasingFunction(Vector2 { X: 0.16, Y: 1.0 }, Vector2 { X: 0.3, Y: 1.0 })
}

/// With linear time control points the y component is exactly smoothstep.
fn ease_both(c: &Compositor) -> Result<CubicBezierEasingFunction> {
    c.CreateCubicBezierEasingFunction(Vector2 { X: 1.0 / 3.0, Y: 0.0 }, Vector2 { X: 2.0 / 3.0, Y: 1.0 })
}

/// Solve the time component of the same cubic Bezier as `ease`. Its derivative
/// stays positive, so Newton's method converges in a few iterations.
pub fn ease_out(t: f32) -> f32 {
    let mut u = t;
    for _ in 0..5 {
        let x = ((0.58 * u - 0.06) * u + 0.48) * u;
        let dx = (1.74 * u - 0.12) * u + 0.48;
        u = (u - (x - t) / dx).clamp(0.0, 1.0);
    }
    1.0 - (1.0 - u).powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lens_popups_keep_one_hairline_and_blur_only_under_their_content() -> Result<()> {
        use windows::Win32::System::WinRT::*;
        let options = DispatcherQueueOptions { dwSize: size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA };
        let _queue = unsafe { CreateDispatcherQueueController(options)? };
        let gfx = Gfx::new()?;
        let mut style = GlassStyle::new(&gfx, Backdrop::Live, 1.5, (0.8, 1.0), (0.0, 1.0))?;
        style.lens = true;
        let pal = Palette::glass(true, 0.6);
        for kind in [OverlapKind::Menu, OverlapKind::Tooltip] {
            let mut popup = Glass::new(&gfx, (1200.0, 800.0))?;
            popup.over(kind)?;
            let overlap = &popup.frost.as_ref().unwrap().visual;
            popup.style(&style, &pal)?;
            assert!(overlap.IsVisible()?);
            assert_eq!(overlap.Parent()?, popup.content.Parent()?);
            let brush = overlap.Brush()?.cast::<CompositionEffectBrush>()?;
            brush.GetSourceParameter(h!("below"))?.cast::<CompositionBackdropBrush>()?;
            assert!(!popup.backdrop.IsVisible()? && !popup.tint.IsVisible()? && !popup.shadow.IsVisible()?);
            assert_eq!(popup.popup_frost(&style).unwrap().popup_shadow, [0.0, 9.0, 0.8, 51.0]);
            assert!(popup.rim.IsVisible()?);
            assert_eq!(popup.rim.Shapes()?.Size()?, 1);
            let line = popup.rim.Shapes()?.GetAt(0)?.cast::<CompositionSpriteShape>()?;
            line.Geometry()?.cast::<CompositionRoundedRectangleGeometry>()?;
            assert_eq!(line.StrokeThickness()?, 1.0);
            assert!(line.StrokeBrush()?.cast::<CompositionColorBrush>()?.Color()?.A > 0);
            popup.style(&style.plain(false), &pal)?;
            assert_eq!(overlap.IsVisible()?, kind == OverlapKind::Menu);
            assert!(popup.shadow.IsVisible()?);
            popup.style(&style, &pal)?;
            assert!(overlap.IsVisible()? && popup.rim.IsVisible()?);
        }

        let mut folder = Glass::new(&gfx, (1200.0, 800.0))?;
        folder.over(OverlapKind::Folder)?;
        folder.style(&style, &pal)?;
        assert!(!folder.frost.as_ref().unwrap().visual.IsVisible()? && !folder.rim.IsVisible()?);
        assert!(folder.popup_frost(&style).is_none());
        Ok(())
    }

    #[test]
    fn live_panel_and_content_clip_shrink_together() -> Result<()> {
        use windows::Win32::System::WinRT::*;
        let options = DispatcherQueueOptions { dwSize: size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA };
        let _queue = unsafe { CreateDispatcherQueueController(options)? };
        let gfx = Gfx::new()?;
        let glass = Glass::new(&gfx, (1920.0, 1080.0))?;
        let mut style = GlassStyle::new(&gfx, Backdrop::Solid, 1.0, (0.0, 1.0), (0.0, 1.0))?;
        style.lens = true;
        glass.style(&style, &Palette::glass(false, 0.62))?;
        glass.set_anchor(0.5, 1.0)?;
        let small = Shape { rect: rect(890.0, 1028.0, 140.0, 40.0), radius: 20.0 };
        glass.move_to(Shape { rect: rect(620.0, 368.0, 680.0, 700.0), radius: 32.0 }, None)?;
        // Sample frame zero at the exact starting height. A few microseconds
        // into the spring, f32 rounding can put it one ULP above 700.
        let start = Instant::now();
        glass.move_to(small, Some(Spring::new(37.8, 1.0)))?;
        let mut previous = 700.0;
        for frame in 0..32 {
            let now = start + Duration::from_millis(8 * frame);
            glass.sync_lens(now)?;
            let shape = glass.shape(now);
            assert!(shape.rect.h <= previous && shape.rect.h >= small.rect.h, "frame {frame}: {previous} -> {}", shape.rect.h);
            previous = shape.rect.h;
            for (name, expected) in NAMES.into_iter().zip(glass.numbers(shape)) {
                let mut actual = 0.0;
                glass.props.TryGetScalar(name, &mut actual)?;
                assert!((expected - actual).abs() < 0.001, "frame {frame} {name}: {expected} vs {actual}");
            }
        }
        assert_eq!(glass.shape(start + Duration::from_secs(1)), small);
        assert!(!glass.animating(start + Duration::from_secs(1)));
        Ok(())
    }

    #[test]
    fn lens_uses_the_compositor_curve() {
        for i in 0..=100 {
            let u = i as f32 / 100.0;
            let v = 1.0 - u;
            let time = 3.0 * v * v * u * 0.16 + 3.0 * v * u * u * 0.3 + u.powi(3);
            assert!((ease_out(time) - (1.0 - v.powi(3))).abs() < 1e-5);
        }
    }

    #[test]
    fn reversing_an_opening_keeps_its_scale_and_opacity() {
        let start = Instant::now();
        let time = Duration::from_millis(140);
        let enter = Transition { start, time, pivot: (10.0, 20.0), from: (0.0, 0.93), to: (1.0, 1.0), smooth_exit: false };
        let at = start + time / 5;
        let from = enter.at(at);
        let leave = Transition { start: at, from, to: (0.0, 0.96), smooth_exit: true, ..enter };
        assert_eq!(leave.at(at), enter.at(at));
        assert!(from.0 > 0.0 && from.0 < 1.0 && from.1 > 0.93 && from.1 < 1.0);
        assert_eq!(leave.at(at + time / 2).0, from.0 / 2.0);
        assert_eq!(leave.at(at + time), (0.0, 0.96));
        let fold = Transition { from: (1.0, 1.0), to: (0.0, 1.0), ..leave };
        assert_eq!(fold.at(at + time / 2).1, 1.0);
    }
}
