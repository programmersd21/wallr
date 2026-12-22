// Embedded at build time so the installed binary doesn't need the shader
// sources next to it at runtime.
pub const EFFECTS_SHADER: &str = include_str!("../../shaders/effects.wgsl");
pub const NV12_TO_RGB_SHADER: &str = include_str!("../../shaders/nv12_to_rgb.wgsl");

#[cfg(test)]
mod tests {
    use super::{EFFECTS_SHADER, NV12_TO_RGB_SHADER};

    // naga parses and type-checks WGSL on the CPU, so the shaders get
    // verified in CI even on machines without a GPU.
    fn validate(source: &str) {
        let module = naga::front::wgsl::parse_str(source).expect("bundled WGSL should parse");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("bundled WGSL should validate");
    }

    #[test]
    fn bundled_effect_shader_validates() {
        validate(EFFECTS_SHADER);
    }

    #[test]
    fn bundled_nv12_shader_validates() {
        validate(NV12_TO_RGB_SHADER);
    }
}
