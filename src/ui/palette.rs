//! Apple-inspired neutral Graphite (Dark) & Porcelain (Light) color palettes,
//! auto-synced with Windows theme + color interpolation helpers for gradients & animations.

use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub canvas: u32,
    pub header: u32,
    pub card: u32,
    pub card_result: u32,
    pub subtle: u32,
    pub border: u32,
    pub border_accent: u32,
    pub accent: u32,
    pub accent_hover: u32,
    pub accent_press: u32,
    pub accent_soft: u32,
    pub accent_ink: u32,
    pub accent_text: u32,
    pub ink: u32,
    pub muted: u32,
    pub hover: u32,
    pub pressed: u32,
    pub disabled: u32,
    pub disabled_ink: u32,
    pub success: u32,
    pub error: u32,
}

/// Apple Porcelain Light Mode — pure neutral alabaster canvas + crisp white cards,
/// reserving vibrant Apple blue strictly for primary CTAs and active states.
pub const LIGHT_PALETTE: Palette = Palette {
    dark: false,
    canvas: 0xF5F5F7,
    header: 0xF6F6F8,
    card: 0xFFFFFF,
    card_result: 0xFFFFFF,
    subtle: 0xEFEFF2,
    border: 0xE2E2E7,
    border_accent: 0xB8D4FE,
    accent: 0x007AFF,
    accent_hover: 0x006CE0,
    accent_press: 0x005AC2,
    accent_soft: 0xEAF3FF,
    accent_ink: 0xFFFFFF,
    accent_text: 0x0066D6,
    ink: 0x1D1D1F,
    muted: 0x6E6E73,
    hover: 0xE8E8ED,
    pressed: 0xDCDCE3,
    disabled: 0xECECF0,
    disabled_ink: 0xAEAEB2,
    success: 0x24A148,
    error: 0xE03127,
};

/// Apple Graphite Dark Mode — pure neutral charcoal surfaces (#1C1C1E / #252528),
/// subtle translucent glass edges, zero muddy blue-gray tint.
pub const DARK_PALETTE: Palette = Palette {
    dark: true,
    canvas: 0x1C1C1E,
    header: 0x202023,
    card: 0x252528,
    card_result: 0x27272B,
    subtle: 0x2C2C30,
    border: 0x38383C,
    border_accent: 0x2959A8,
    accent: 0x0A84FF,
    accent_hover: 0x2994FF,
    accent_press: 0x0071E3,
    accent_soft: 0x1A2F4A,
    accent_ink: 0xFFFFFF,
    accent_text: 0x64B5FF,
    ink: 0xF5F5F7,
    muted: 0x98989D,
    hover: 0x323237,
    pressed: 0x3D3D43,
    disabled: 0x2A2A2E,
    disabled_ink: 0x636366,
    success: 0x30D158,
    error: 0xFF453A,
};

impl Palette {
    pub fn for_dark(dark: bool) -> Self {
        if dark {
            DARK_PALETTE
        } else {
            LIGHT_PALETTE
        }
    }

    /// Semantic accent color for inline code / monospace spans in light and dark modes.
    pub const fn code_accent(&self) -> u32 {
        if self.dark {
            0x7DD3FC
        } else {
            0x0369A1
        }
    }
}

pub fn d2d_color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
        g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
        b: (rgb & 0xFF) as f32 / 255.0,
        a: alpha,
    }
}

/// Linearly interpolate two 24-bit `0xRRGGBB` colors by `t` in `0.0..=1.0`.
pub fn blend_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    let r = (((a >> 16) & 0xFF) as f32 * inv + ((b >> 16) & 0xFF) as f32 * t)
        .round()
        .clamp(0.0, 255.0) as u32;
    let g = (((a >> 8) & 0xFF) as f32 * inv + ((b >> 8) & 0xFF) as f32 * t)
        .round()
        .clamp(0.0, 255.0) as u32;
    let bl = ((a & 0xFF) as f32 * inv + (b & 0xFF) as f32 * t)
        .round()
        .clamp(0.0, 255.0) as u32;
    (r << 16) | (g << 8) | bl
}

/// Lighten a 24-bit RGB color toward white by `amount` (`0.0..=1.0`).
pub fn lighten_rgb(rgb: u32, amount: f32) -> u32 {
    blend_rgb(rgb, 0xFFFFFF, amount)
}

/// Darken a 24-bit RGB color toward black by `amount` (`0.0..=1.0`).
pub fn darken_rgb(rgb: u32, amount: f32) -> u32 {
    blend_rgb(rgb, 0x000000, amount)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_interpolation_and_neutral_apple_palettes_hold() {
        assert_eq!(blend_rgb(0x000000, 0xFFFFFF, 0.0), 0x000000);
        assert_eq!(blend_rgb(0x000000, 0xFFFFFF, 1.0), 0xFFFFFF);
        assert_eq!(blend_rgb(0x000000, 0xFFFFFF, 0.5), 0x808080);
        assert_eq!(lighten_rgb(0x000000, 1.0), 0xFFFFFF);
        assert_eq!(darken_rgb(0xFFFFFF, 1.0), 0x000000);
        assert_eq!(DARK_PALETTE.canvas, 0x1C1C1E);
        assert_eq!(LIGHT_PALETTE.canvas, 0xF5F5F7);
        assert_eq!(DARK_PALETTE.code_accent(), 0x7DD3FC);
        assert_eq!(LIGHT_PALETTE.code_accent(), 0x0369A1);
    }
}
