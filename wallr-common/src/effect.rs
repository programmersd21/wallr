use serde::{Deserialize, Serialize};

/// every transition the renderer knows. the variants themselves are just
/// data - what the shader actually does is keyed by the `effect_type` numbers
/// assigned in `compute_effect_uniforms`, which must match effects.wgsl.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Fade(FadeParams),
    Wipe(WipeParams),
    Slide(SlideParams),
    Wave(WaveParams),
    Grow(GrowParams),
    Outer(OuterParams),
    LiquidGlass(TransitionParams),
    CrossZoom(TransitionParams),
    RgbGlitch(TransitionParams),
    LiquidWarp(TransitionParams),
    LightSweep(TransitionParams),
    MosaicDissolve(TransitionParams),
    RippleWipe(TransitionParams),
    Doorway(TransitionParams),
    Swirl(TransitionParams),
    Pixelize(TransitionParams),
    Tracing(TransitionParams),
    CharacterTrace(TransitionParams),
    Colony(TransitionParams),
    /// A WGSL transition stored in `$XDG_CONFIG_HOME/wallr/effects`.
    Custom(String),
}

/// shared params for the shader-driven transitions: how strong the effect is
/// and how it eases over time. intensity gets clamped to 0..3 when uploaded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TransitionParams {
    #[serde(default = "default_one")]
    pub intensity: f32,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for TransitionParams {
    fn default() -> Self {
        Self {
            intensity: 1.0,
            easing: Easing::Bezier,
        }
    }
}

// hand-written because an effect can be written two ways: a bare name
// ("fade") or a single-entry map ({"fade": {...params}}). the derive only
// knows the externally-tagged map form.
impl<'de> Deserialize<'de> for Effect {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EffectVisitor;

        impl<'de> serde::de::Visitor<'de> for EffectVisitor {
            type Value = Effect;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string or a map representing an effect")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "fade" => Ok(Effect::Fade(FadeParams::default())),
                    "wipe" => Ok(Effect::Wipe(WipeParams::default())),
                    "slide" => Ok(Effect::Slide(SlideParams::default())),
                    "wave" => Ok(Effect::Wave(WaveParams::default())),
                    "grow" => Ok(Effect::Grow(GrowParams::default())),
                    "outer" => Ok(Effect::Outer(OuterParams::default())),
                    "liquid_glass" | "liquid-glass" => {
                        Ok(Effect::LiquidGlass(TransitionParams::default()))
                    }
                    "cross_zoom" | "cross-zoom" => {
                        Ok(Effect::CrossZoom(TransitionParams::default()))
                    }
                    "rgb_glitch" | "rgb-glitch" => {
                        Ok(Effect::RgbGlitch(TransitionParams::default()))
                    }
                    "liquid_warp" | "liquid-warp" => {
                        Ok(Effect::LiquidWarp(TransitionParams::default()))
                    }
                    "light_sweep" | "light-sweep" => {
                        Ok(Effect::LightSweep(TransitionParams::default()))
                    }
                    "mosaic_dissolve" | "mosaic-dissolve" => {
                        Ok(Effect::MosaicDissolve(TransitionParams::default()))
                    }
                    "ripple_wipe" | "ripple-wipe" => {
                        Ok(Effect::RippleWipe(TransitionParams::default()))
                    }
                    "doorway" => Ok(Effect::Doorway(TransitionParams::default())),
                    "swirl" => Ok(Effect::Swirl(TransitionParams::default())),
                    "pixelize" => Ok(Effect::Pixelize(TransitionParams::default())),
                    "tracing" | "edge_trace" | "edge-trace" => {
                        Ok(Effect::Tracing(TransitionParams::default()))
                    }
                    "character_trace" | "character-trace" => {
                        Ok(Effect::CharacterTrace(TransitionParams::default()))
                    }
                    "colony" | "organic_colony" | "organic-colony" => {
                        Ok(Effect::Colony(TransitionParams::default()))
                    }
                    value if is_custom_effect_name(value) => Ok(Effect::Custom(value.to_string())),
                    _ => Err(E::custom(format!("unknown effect type: {}", value))),
                }
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                // only ever one entry: {"effect_name": params}
                let key: String = map
                    .next_key()?
                    .ok_or_else(|| serde::de::Error::custom("expected a key in Effect map"))?;

                match key.as_str() {
                    "fade" => Ok(Effect::Fade(map.next_value()?)),
                    "wipe" => Ok(Effect::Wipe(map.next_value()?)),
                    "slide" => Ok(Effect::Slide(map.next_value()?)),
                    "wave" => Ok(Effect::Wave(map.next_value()?)),
                    "grow" => Ok(Effect::Grow(map.next_value()?)),
                    "outer" => Ok(Effect::Outer(map.next_value()?)),
                    "liquid_glass" | "liquid-glass" => Ok(Effect::LiquidGlass(map.next_value()?)),
                    "cross_zoom" | "cross-zoom" => Ok(Effect::CrossZoom(map.next_value()?)),
                    "rgb_glitch" | "rgb-glitch" => Ok(Effect::RgbGlitch(map.next_value()?)),
                    "liquid_warp" | "liquid-warp" => Ok(Effect::LiquidWarp(map.next_value()?)),
                    "light_sweep" | "light-sweep" => Ok(Effect::LightSweep(map.next_value()?)),
                    "mosaic_dissolve" | "mosaic-dissolve" => {
                        Ok(Effect::MosaicDissolve(map.next_value()?))
                    }
                    "ripple_wipe" | "ripple-wipe" => Ok(Effect::RippleWipe(map.next_value()?)),
                    "doorway" => Ok(Effect::Doorway(map.next_value()?)),
                    "swirl" => Ok(Effect::Swirl(map.next_value()?)),
                    "pixelize" => Ok(Effect::Pixelize(map.next_value()?)),
                    "tracing" | "edge_trace" | "edge-trace" => {
                        Ok(Effect::Tracing(map.next_value()?))
                    }
                    "character_trace" | "character-trace" => {
                        Ok(Effect::CharacterTrace(map.next_value()?))
                    }
                    "colony" | "organic_colony" | "organic-colony" => {
                        Ok(Effect::Colony(map.next_value()?))
                    }
                    "custom" => Ok(Effect::Custom(map.next_value()?)),
                    key if is_custom_effect_name(key) => {
                        let _: serde::de::IgnoredAny = map.next_value()?;
                        Ok(Effect::Custom(key.to_string()))
                    }
                    _ => Err(serde::de::Error::custom(format!(
                        "unknown effect type: {}",
                        key
                    ))),
                }
            }
        }

        deserializer.deserialize_any(EffectVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FadeParams {
    #[serde(default)]
    pub from: f32,
    #[serde(default = "default_one")]
    pub to: f32,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for FadeParams {
    fn default() -> Self {
        Self {
            from: 0.0,
            to: 1.0,
            easing: Easing::Bezier,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WipeParams {
    #[serde(default)]
    pub direction: WipeDirection,
    #[serde(default = "default_wipe_softness")]
    pub softness: f32,
    /// sweep angle in degrees; when set it wins over `direction`.
    #[serde(default)]
    pub angle: Option<f32>,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for WipeParams {
    fn default() -> Self {
        Self {
            direction: WipeDirection::Left,
            softness: 0.006,
            angle: None,
            easing: Easing::Bezier,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum WipeDirection {
    #[default]
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SlideParams {
    #[serde(default)]
    pub direction: SlideDirection,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for SlideParams {
    fn default() -> Self {
        Self {
            direction: SlideDirection::Left,
            easing: Easing::Bezier,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SlideDirection {
    #[default]
    Left,
    Right,
    Up,
    Down,
}

/// where an effect starts from. `Custom` is in normalized uv space, so
/// (0, 0) is top-left and (1, 1) bottom-right.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    #[default]
    Center,
    Cursor,
    Custom(f32, f32),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WaveParams {
    #[serde(default = "default_wave_frequency")]
    pub frequency: f32,
    #[serde(default = "default_wave_amplitude")]
    pub amplitude: f32,
    #[serde(default)]
    pub angle: Option<f32>,
    /// wave center. an explicit `--origin` wins when no angle is given;
    /// an angle derives the center from the sweep direction instead.
    #[serde(default)]
    pub origin: Origin,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for WaveParams {
    fn default() -> Self {
        Self {
            frequency: 3.0,
            amplitude: 0.05,
            angle: None,
            origin: Origin::Center,
            easing: Easing::Bezier,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GrowParams {
    #[serde(default)]
    pub origin: Origin,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for GrowParams {
    fn default() -> Self {
        Self {
            origin: Origin::Center,
            easing: Easing::Bezier,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OuterParams {
    #[serde(default)]
    pub origin: Origin,
    #[serde(default = "default_easing")]
    pub easing: Easing,
}

impl Default for OuterParams {
    fn default() -> Self {
        Self {
            origin: Origin::Center,
            easing: Easing::Bezier,
        }
    }
}

/// the curve that shapes progress over a transition. serde also accepts the
/// css spellings ("ease-in", ...) as aliases.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[clap(rename_all = "snake_case")]
pub enum Easing {
    Linear,
    #[serde(alias = "ease-in")]
    EaseIn,
    #[serde(alias = "ease-out")]
    EaseOut,
    #[serde(alias = "ease-in-out")]
    #[default]
    EaseInOut,
    /// cubic-bezier(.54, 0, .34, .99): awww's default transition curve.
    /// evaluated on the cpu once per frame and sent with linear passthrough,
    /// since the shader only implements fixed curves.
    Bezier,
}

// serde attribute defaults need named fns, so these tiny ones exist.
fn default_one() -> f32 {
    1.0
}

fn default_easing() -> Easing {
    Easing::Bezier
}

fn default_wipe_softness() -> f32 {
    0.006
}
fn default_wave_frequency() -> f32 {
    3.0
}
fn default_wave_amplitude() -> f32 {
    0.05
}

/// cubic-bezier y(x) with awww's default control points, in the style of
/// gre/bezier-easing (the same family awww ports): newton-raphson with a
/// bisection fallback for the cases where the slope is too flat to converge.
fn cubic_bezier_y(x: f32) -> f32 {
    const X1: f32 = 0.54;
    const Y1: f32 = 0.0;
    const X2: f32 = 0.34;
    const Y2: f32 = 0.99;
    fn sample_curve_x(t: f32) -> f32 {
        ((1.0 - 3.0 * X2 + 3.0 * X1) * t + (3.0 * X2 - 6.0 * X1)) * t * t + 3.0 * X1 * t
    }
    fn sample_curve_y(t: f32) -> f32 {
        ((1.0 - 3.0 * Y2 + 3.0 * Y1) * t + (3.0 * Y2 - 6.0 * Y1)) * t * t + 3.0 * Y1 * t
    }
    fn sample_slope_x(t: f32) -> f32 {
        3.0 * (1.0 - 3.0 * X2 + 3.0 * X1) * t * t + 2.0 * (3.0 * X2 - 6.0 * X1) * t + 3.0 * X1
    }
    let mut t = x.clamp(0.0, 1.0);
    // five newton steps is plenty for f32; the slope check bails out on the
    // flat parts where newton would shoot off to infinity.
    for _ in 0..5 {
        let slope = sample_slope_x(t);
        if slope.abs() < 1e-4 {
            break;
        }
        t -= (sample_curve_x(t) - x) / slope;
    }
    // newton wandered outside [0,1]: bisect instead, it's slower but can't fail.
    if !(0.0..=1.0).contains(&t) {
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        t = x;
        while hi - lo > 1e-4 {
            if sample_curve_x(t) < x {
                lo = t;
            } else {
                hi = t;
            }
            t = (lo + hi) / 2.0;
        }
    }
    sample_curve_y(t.clamp(0.0, 1.0))
}

/// the exact struct effects.wgsl expects. `#[repr(C)]` + Pod means field
/// order and padding are load-bearing - don't rearrange fields without
/// updating the shader too.
#[repr(C)]
#[derive(Debug, Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct EffectUniforms {
    pub effect_type: u32,
    pub progress: f32,
    pub param_a: f32,
    pub param_b: f32,
    pub param_c: f32,
    pub param_d: f32,
    pub origin: [f32; 2],
    pub direction: [f32; 2],
    pub easing: u32,
}

/// packs an effect plus the current progress into the flat uniform block the
/// shader reads. runs once per frame, so it allocates nothing and does no
/// clever matching - just a big switch.
///
/// `param_a..d` mean different things per effect type; effects.wgsl is the
/// only place that knows the interpretation, so keep them in sync.
pub fn compute_effect_uniforms(effect: &Effect, progress: f32) -> EffectUniforms {
    let progress = progress.clamp(0.0, 1.0);
    // the shader only knows linear + three fixed curves, so bezier is folded
    // into progress on the cpu and passed through as linear.
    let easing_index = |e: &Easing| match e {
        Easing::Linear | Easing::Bezier => 0,
        Easing::EaseIn => 1,
        Easing::EaseOut => 2,
        Easing::EaseInOut => 3,
    };
    // bezier is pre-evaluated here (once per frame) and sent with linear
    // passthrough; the shader only implements fixed curves.
    let eased = |easing: &Easing| match easing {
        Easing::Bezier => cubic_bezier_y(progress),
        _ => progress,
    };
    match effect {
        Effect::Fade(params) => EffectUniforms {
            effect_type: 0,
            progress: eased(&params.easing),
            param_a: params.from,
            param_b: params.to,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Wipe(params) => {
            let (dir_vec, origin) = if let Some(angle_deg) = params.angle {
                // awww angle convention: 0 = right-to-left, 90 = top-to-bottom,
                // 270 = bottom-to-top. -sin keeps uv y (top-left origin) aligned.
                let rad = angle_deg.to_radians();
                (
                    [rad.cos(), -rad.sin()],
                    [0.5 - 0.5 * rad.cos(), 0.5 + 0.5 * rad.sin()],
                )
            } else {
                match params.direction {
                    WipeDirection::Left => ([-1.0, 0.0], [0.0, 0.5]),
                    WipeDirection::Right => ([1.0, 0.0], [1.0, 0.5]),
                    WipeDirection::Up => ([0.0, -1.0], [0.5, 0.0]),
                    WipeDirection::Down => ([0.0, 1.0], [0.5, 1.0]),
                }
            };
            EffectUniforms {
                effect_type: 1,
                progress: eased(&params.easing),
                param_a: params.softness,
                param_b: 0.0,
                param_c: 0.0,
                param_d: 0.0,
                origin,
                direction: dir_vec,
                easing: easing_index(&params.easing),
            }
        }
        Effect::Slide(params) => {
            let (dir_vec, origin) = match params.direction {
                SlideDirection::Left => ([-1.0, 0.0], [0.0, 0.5]),
                SlideDirection::Right => ([1.0, 0.0], [1.0, 0.5]),
                SlideDirection::Up => ([0.0, -1.0], [0.5, 0.0]),
                SlideDirection::Down => ([0.0, 1.0], [0.5, 1.0]),
            };
            EffectUniforms {
                effect_type: 2,
                progress: eased(&params.easing),
                param_a: 0.0,
                param_b: 0.0,
                param_c: 0.0,
                param_d: 0.0,
                origin,
                direction: dir_vec,
                easing: easing_index(&params.easing),
            }
        }
        Effect::Wave(params) => {
            // an angle overrides an explicit origin - that precedence is
            // pinned down by the wave test at the bottom of this file.
            let (dir_vec, origin) = if let Some(angle_deg) = params.angle {
                let rad = angle_deg.to_radians();
                (
                    [rad.cos(), rad.sin()],
                    [0.5 + 0.5 * rad.cos(), 0.5 - 0.5 * rad.sin()],
                )
            } else {
                let origin = match params.origin {
                    Origin::Center | Origin::Cursor => [0.5, 0.5],
                    Origin::Custom(x, y) => [x, y],
                };
                ([0.0, 0.0], origin)
            };
            EffectUniforms {
                effect_type: 3,
                progress: eased(&params.easing),
                param_a: params.frequency,
                param_b: params.amplitude,
                param_c: 0.0,
                param_d: 0.0,
                origin,
                direction: dir_vec,
                easing: easing_index(&params.easing),
            }
        }
        Effect::Grow(params) => {
            let orig = match params.origin {
                Origin::Center | Origin::Cursor => [0.5, 0.5],
                Origin::Custom(x, y) => [x, y],
            };
            EffectUniforms {
                effect_type: 4,
                progress: eased(&params.easing),
                param_a: 0.0,
                param_b: 0.0,
                param_c: 0.0,
                param_d: 0.0,
                origin: orig,
                direction: [0.0, 0.0],
                easing: easing_index(&params.easing),
            }
        }
        Effect::Outer(params) => {
            let orig = match params.origin {
                Origin::Center | Origin::Cursor => [0.5, 0.5],
                Origin::Custom(x, y) => [x, y],
            };
            EffectUniforms {
                effect_type: 5,
                progress: eased(&params.easing),
                param_a: 0.0,
                param_b: 0.0,
                param_c: 0.0,
                param_d: 0.0,
                origin: orig,
                direction: [0.0, 0.0],
                easing: easing_index(&params.easing),
            }
        }
        Effect::LiquidGlass(params) => EffectUniforms {
            effect_type: 6,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [1.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::CrossZoom(params) => EffectUniforms {
            effect_type: 7,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::RgbGlitch(params) => EffectUniforms {
            effect_type: 8,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [1.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::LiquidWarp(params) => EffectUniforms {
            effect_type: 9,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [1.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::LightSweep(params) => EffectUniforms {
            effect_type: 10,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [1.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::MosaicDissolve(params) => EffectUniforms {
            effect_type: 11,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::RippleWipe(params) => EffectUniforms {
            effect_type: 12,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Doorway(params) => EffectUniforms {
            effect_type: 13,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Swirl(params) => EffectUniforms {
            effect_type: 14,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Pixelize(params) => EffectUniforms {
            effect_type: 15,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Tracing(params) => EffectUniforms {
            effect_type: 16,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [1.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::CharacterTrace(params) => EffectUniforms {
            effect_type: 17,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [1.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Colony(params) => EffectUniforms {
            effect_type: 18,
            progress: eased(&params.easing),
            param_a: params.intensity.clamp(0.0, 3.0),
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: easing_index(&params.easing),
        },
        Effect::Custom(_) => EffectUniforms {
            effect_type: 0,
            progress,
            param_a: 0.0,
            param_b: 0.0,
            param_c: 0.0,
            param_d: 0.0,
            origin: [0.5, 0.5],
            direction: [0.0, 0.0],
            easing: 0,
        },
    }
}

/// parse an effect name into its default `Effect`.
/// accepts wallr names plus the directional aliases familiar from awww:
/// `simple`, `left`, `right`, `top`, `bottom`, `center`, `any`, and `random`.
pub fn effect_from_name(name: &str) -> Option<Effect> {
    // no rng dependency here, so "random" just seeds off the clock. good
    // enough for a wallpaper transition, definitely not good enough for dice.
    let seed = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
    };
    Some(match name {
        // `simple` is a plain linear crossfade, matching awww's constant
        // byte-step feel; `fade` keeps the eased (bezier-like) polish.
        "simple" => Effect::Fade(FadeParams {
            easing: Easing::Linear,
            ..FadeParams::default()
        }),
        "fade" => Effect::Fade(FadeParams::default()),
        "wipe" => Effect::Wipe(WipeParams::default()),
        "slide" => Effect::Slide(SlideParams::default()),
        "left" => Effect::Slide(SlideParams {
            direction: SlideDirection::Left,
            ..SlideParams::default()
        }),
        "right" => Effect::Slide(SlideParams {
            direction: SlideDirection::Right,
            ..SlideParams::default()
        }),
        "top" => Effect::Slide(SlideParams {
            direction: SlideDirection::Up,
            ..SlideParams::default()
        }),
        "bottom" => Effect::Slide(SlideParams {
            direction: SlideDirection::Down,
            ..SlideParams::default()
        }),
        "wave" => Effect::Wave(WaveParams::default()),
        "grow" => Effect::Grow(GrowParams::default()),
        "center" => Effect::Grow(GrowParams::default()),
        "outer" => Effect::Outer(OuterParams::default()),
        "liquid_glass" | "liquid-glass" => Effect::LiquidGlass(TransitionParams::default()),
        "cross_zoom" | "cross-zoom" => Effect::CrossZoom(TransitionParams::default()),
        "rgb_glitch" | "rgb-glitch" => Effect::RgbGlitch(TransitionParams::default()),
        "liquid_warp" | "liquid-warp" => Effect::LiquidWarp(TransitionParams::default()),
        "light_sweep" | "light-sweep" => Effect::LightSweep(TransitionParams::default()),
        "mosaic_dissolve" | "mosaic-dissolve" => {
            Effect::MosaicDissolve(TransitionParams::default())
        }
        "ripple_wipe" | "ripple-wipe" => Effect::RippleWipe(TransitionParams::default()),
        "doorway" => Effect::Doorway(TransitionParams::default()),
        "swirl" => Effect::Swirl(TransitionParams::default()),
        "pixelize" => Effect::Pixelize(TransitionParams::default()),
        "tracing" | "edge_trace" | "edge-trace" => Effect::Tracing(TransitionParams::default()),
        "character_trace" | "character-trace" => {
            Effect::CharacterTrace(TransitionParams::default())
        }
        "colony" | "organic_colony" | "organic-colony" => {
            Effect::Colony(TransitionParams::default())
        }
        "any" => {
            // x and y are different decimal slices of the same timestamp.
            // crude, but they land in different places of the screen.
            let value = seed();
            let origin = Origin::Custom(
                (value % 1000) as f32 / 1000.0,
                ((value / 1000) % 1000) as f32 / 1000.0,
            );
            // grow and outer are the two that care about an origin.
            if value % 2 == 0 {
                Effect::Grow(GrowParams {
                    origin,
                    ..GrowParams::default()
                })
            } else {
                Effect::Outer(OuterParams {
                    origin,
                    ..OuterParams::default()
                })
            }
        }
        // only the classic five - the newer shader effects aren't in the
        // rotation, deliberately or not.
        "random" => match seed() % 5 {
            0 => Effect::Fade(FadeParams::default()),
            1 => Effect::Slide(SlideParams::default()),
            2 => Effect::Wave(WaveParams::default()),
            3 => Effect::Grow(GrowParams::default()),
            _ => Effect::Outer(OuterParams::default()),
        },
        _ if is_custom_effect_name(name) => Effect::Custom(name.to_string()),
        _ => return None,
    })
}

/// custom effect identifiers are lowercase filename stems, not paths.
pub fn is_custom_effect_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.ends_with('-')
        && !name.contains("--")
        && !matches!(
            name,
            "simple"
                | "left"
                | "right"
                | "top"
                | "bottom"
                | "center"
                | "any"
                | "random"
                | "liquid-glass"
                | "cross-zoom"
                | "rgb-glitch"
                | "liquid-warp"
                | "light-sweep"
                | "mosaic-dissolve"
                | "ripple-wipe"
                | "edge-trace"
                | "character-trace"
                | "organic-colony"
        )
        && !effect_names().contains(&name)
}

/// canonical effect names. directional and convenience aliases (`simple`,
/// `left`, `right`, `top`, `bottom`, `center`, `any`, `random`) still map
/// through `effect_from_name`; this list drives CLI help and errors so
/// users see canonical transitions rather than every alias. add new effects
/// here and in `effect_from_name` or the cli will pretend they don't exist.
pub fn effect_names() -> &'static [&'static str] {
    &[
        "fade",
        "wipe",
        "slide",
        "wave",
        "grow",
        "outer",
        "liquid_glass",
        "cross_zoom",
        "rgb_glitch",
        "liquid_warp",
        "light_sweep",
        "mosaic_dissolve",
        "ripple_wipe",
        "doorway",
        "swirl",
        "pixelize",
        "tracing",
        "character_trace",
        "colony",
    ]
}

/// cli overrides collected in one bag so `apply_effect_overrides` doesn't
/// need a dozen arguments. everything is optional: None means "leave the
/// effect's own value alone".
#[derive(Debug, Clone, Default)]
pub struct EffectOverrides {
    pub origin: Option<(f32, f32)>,
    pub origin_preset: Option<String>,
    pub direction: Option<[f32; 2]>,
    pub angle: Option<f32>,
    pub easing: Option<Easing>,
    pub from: Option<f32>,
    pub to: Option<f32>,
    pub frequency: Option<f32>,
    pub amplitude: Option<f32>,
    pub softness: Option<f32>,
}

// named origins for --origin. anything unrecognized quietly becomes center;
// the cli is expected to have restricted the values already.
fn origin_from_preset(preset: &str) -> (f32, f32) {
    match preset {
        "top_left" => (0.0, 0.0),
        "top" => (0.5, 0.0),
        "top_right" => (1.0, 0.0),
        "left" => (0.0, 0.5),
        "center" => (0.5, 0.5),
        "right" => (1.0, 0.5),
        "bottom_left" => (0.0, 1.0),
        "bottom" => (0.5, 1.0),
        "bottom_right" => (1.0, 1.0),
        _ => (0.5, 0.5),
    }
}

/// apply cli-style overrides to an effect, mutating it in place. an explicit
/// origin beats a preset name, and effects ignore overrides they have no
/// field for (a fade has no origin, for instance).
pub fn apply_effect_overrides(effect: &mut Effect, o: &EffectOverrides) {
    let origin = o
        .origin
        .or_else(|| o.origin_preset.as_ref().map(|p| origin_from_preset(p)));

    match effect {
        Effect::Fade(p) => {
            if let Some(v) = o.from {
                p.from = v;
            }
            if let Some(v) = o.to {
                p.to = v;
            }
            if let Some(e) = o.easing {
                p.easing = e;
            }
        }
        Effect::Wipe(p) => {
            if let Some(s) = o.softness {
                p.softness = s;
            }
            if let Some(a) = o.angle {
                p.angle = Some(a);
            }
            if let Some(e) = o.easing {
                p.easing = e;
            }
            if let Some(d) = o.direction {
                // note the sign flip: a [0, 1] override becomes `Up`, whose
                // shader vector is [0, -1]. i assume this translates awww's
                // y-up cli convention into uv space.
                p.direction = match d {
                    [-1.0, 0.0] => WipeDirection::Left,
                    [1.0, 0.0] => WipeDirection::Right,
                    [0.0, 1.0] => WipeDirection::Up,
                    [0.0, -1.0] => WipeDirection::Down,
                    _ => p.direction,
                };
            }
        }
        Effect::Slide(p) => {
            if let Some(e) = o.easing {
                p.easing = e;
            }
            if let Some(d) = o.direction {
                // same y-flip as wipe above.
                p.direction = match d {
                    [-1.0, 0.0] => SlideDirection::Left,
                    [1.0, 0.0] => SlideDirection::Right,
                    [0.0, 1.0] => SlideDirection::Up,
                    [0.0, -1.0] => SlideDirection::Down,
                    _ => p.direction,
                };
            }
        }
        Effect::Wave(p) => {
            if let Some(v) = o.frequency {
                p.frequency = v;
            }
            if let Some(v) = o.amplitude {
                p.amplitude = v;
            }
            if let Some(a) = o.angle {
                p.angle = Some(a);
            }
            if let Some((x, y)) = origin {
                p.origin = Origin::Custom(x, y);
            }
            if let Some(e) = o.easing {
                p.easing = e;
            }
        }
        Effect::Grow(p) => {
            if let Some((x, y)) = origin {
                p.origin = Origin::Custom(x, y);
            }
            if let Some(e) = o.easing {
                p.easing = e;
            }
        }
        Effect::Outer(p) => {
            if let Some((x, y)) = origin {
                p.origin = Origin::Custom(x, y);
            }
            if let Some(e) = o.easing {
                p.easing = e;
            }
        }
        Effect::LiquidGlass(p)
        | Effect::CrossZoom(p)
        | Effect::RgbGlitch(p)
        | Effect::LiquidWarp(p)
        | Effect::LightSweep(p)
        | Effect::MosaicDissolve(p)
        | Effect::RippleWipe(p)
        | Effect::Doorway(p)
        | Effect::Swirl(p)
        | Effect::Pixelize(p)
        | Effect::Tracing(p)
        | Effect::CharacterTrace(p)
        | Effect::Colony(p) => {
            // these all share TransitionParams, and --amplitude doubles as
            // their intensity knob.
            if let Some(e) = o.easing {
                p.easing = e;
            }
            if let Some(amp) = o.amplitude {
                p.intensity = amp;
            }
        }
        Effect::Custom(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranged_effects_keep_both_endpoints_for_the_shader() {
        // from/to stay fixed while progress moves - the shader lerps between
        // them, so both endpoints must reach it untouched.
        let fade = Effect::Fade(FadeParams {
            from: 0.2,
            to: 0.9,
            easing: Easing::EaseOut,
        });
        let start = compute_effect_uniforms(&fade, 0.0);
        let end = compute_effect_uniforms(&fade, 1.0);
        assert_eq!((start.param_a, start.param_b), (0.2, 0.9));
        assert_eq!((end.param_a, end.param_b), (0.2, 0.9));
    }

    #[test]
    fn awww_direction_aliases_resolve_to_typed_effects() {
        assert!(matches!(effect_from_name("simple"), Some(Effect::Fade(_))));
        assert!(matches!(effect_from_name("left"), Some(Effect::Slide(_))));
        assert!(matches!(effect_from_name("right"), Some(Effect::Slide(_))));
        assert!(matches!(effect_from_name("center"), Some(Effect::Grow(_))));
        assert!(matches!(
            effect_from_name("any"),
            Some(Effect::Grow(_)) | Some(Effect::Outer(_))
        ));
        assert!(effect_from_name("random").is_some());
    }

    #[test]
    fn effect_types_match_shader_arms() {
        // must track effects.wgsl: 0 fade, 1 wipe, 2 slide, 3 wave, 4 grow,
        // 5 outer, and then one arm per shader effect in declaration order.
        let cases = [
            (Effect::Fade(FadeParams::default()), 0),
            (Effect::Wipe(WipeParams::default()), 1),
            (Effect::Slide(SlideParams::default()), 2),
            (Effect::Wave(WaveParams::default()), 3),
            (Effect::Grow(GrowParams::default()), 4),
            (Effect::Outer(OuterParams::default()), 5),
            (Effect::LiquidGlass(TransitionParams::default()), 6),
            (Effect::CrossZoom(TransitionParams::default()), 7),
            (Effect::RgbGlitch(TransitionParams::default()), 8),
            (Effect::LiquidWarp(TransitionParams::default()), 9),
            (Effect::LightSweep(TransitionParams::default()), 10),
            (Effect::MosaicDissolve(TransitionParams::default()), 11),
            (Effect::RippleWipe(TransitionParams::default()), 12),
            (Effect::Doorway(TransitionParams::default()), 13),
            (Effect::Swirl(TransitionParams::default()), 14),
            (Effect::Pixelize(TransitionParams::default()), 15),
            (Effect::Tracing(TransitionParams::default()), 16),
            (Effect::CharacterTrace(TransitionParams::default()), 17),
            (Effect::Colony(TransitionParams::default()), 18),
        ];
        for (effect, expected) in cases {
            assert_eq!(compute_effect_uniforms(&effect, 0.5).effect_type, expected);
        }
    }

    #[test]
    fn removed_effects_no_longer_resolve_as_builtins() {
        // old transition names are gone as built-ins; a well-formed name can
        // still be a user-supplied custom effect, malformed ones cannot.
        for name in ["blur", "zoom", "pixelate", "ripple", "dissolve", "shader"] {
            assert!(
                matches!(effect_from_name(name), Some(Effect::Custom(_))),
                "{name}"
            );
        }
        for name in ["Blur", "../x", "a--b", "-x", "x-", "", "has space", "a/b"] {
            assert_eq!(effect_from_name(name), None, "{name}");
        }
    }

    #[test]
    fn bezier_easing_matches_awww_curve() {
        // endpoints exact, monotonic in between - the cheap properties that
        // catch a broken solver without hardcoding the whole curve.
        assert_eq!(cubic_bezier_y(0.0), 0.0);
        assert_eq!(cubic_bezier_y(1.0), 1.0);
        let mut prev = 0.0;
        let mut i = 1;
        while i <= 20 {
            let y = cubic_bezier_y(i as f32 / 20.0);
            assert!(y >= prev, "bezier must not decrease");
            prev = y;
            i += 1;
        }
        // awww's (.54, 0, .34, .99): slow start, fast middle, soft landing.
        let mid = cubic_bezier_y(0.5);
        assert!((0.4..0.7).contains(&mid), "mid: {mid}");
        assert!(cubic_bezier_y(0.25) < 0.25);
    }

    #[test]
    fn wave_honors_explicit_origin_without_angle() {
        let mut wave = Effect::Wave(WaveParams::default());
        apply_effect_overrides(
            &mut wave,
            &EffectOverrides {
                origin: Some((1.0, 1.0)),
                ..EffectOverrides::default()
            },
        );
        let uniforms = compute_effect_uniforms(&wave, 0.5);
        assert_eq!(uniforms.origin, [1.0, 1.0]);

        // an angle still derives the center from the sweep direction.
        let mut angled = Effect::Wave(WaveParams::default());
        apply_effect_overrides(
            &mut angled,
            &EffectOverrides {
                origin: Some((1.0, 1.0)),
                angle: Some(90.0),
                ..EffectOverrides::default()
            },
        );
        let uniforms = compute_effect_uniforms(&angled, 0.5);
        assert_ne!(uniforms.origin, [1.0, 1.0]);
    }
}
