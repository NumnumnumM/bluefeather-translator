//! 方案 A · 晴空流体 (Fluent Mica) color palettes (Light & Dark, auto-synced with Windows).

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

pub const LIGHT_PALETTE: Palette = Palette {
    dark: false,
    canvas: 0xF4F7FC,
    header: 0xFAFBFD,
    card: 0xFFFFFF,
    card_result: 0xFAFDFF,
    subtle: 0xF5F8FD,
    border: 0xDCE4F0,
    border_accent: 0xBFD7FA,
    accent: 0x2157CF,
    accent_hover: 0x1B4BB8,
    accent_press: 0x153E9A,
    accent_soft: 0xEFF6FF,
    accent_ink: 0xFFFFFF,
    accent_text: 0x1D4ED8,
    ink: 0x151C28,
    muted: 0x64748B,
    hover: 0xEDF3FB,
    pressed: 0xE0E9F6,
    disabled: 0xEDF1F7,
    disabled_ink: 0x94A3B8,
    success: 0x16A34A,
    error: 0xDC2626,
};

pub const DARK_PALETTE: Palette = Palette {
    dark: true,
    canvas: 0x141821,
    header: 0x191F2B,
    card: 0x1E2430,
    card_result: 0x1C2434,
    subtle: 0x232B3A,
    border: 0x2E3748,
    border_accent: 0x2E4F86,
    accent: 0x3B7BF6,
    accent_hover: 0x4E89FA,
    accent_press: 0x2B67DC,
    accent_soft: 0x1D2F4E,
    accent_ink: 0xFFFFFF,
    accent_text: 0x93C5FD,
    ink: 0xEDF2FA,
    muted: 0x94A3B8,
    hover: 0x2A3344,
    pressed: 0x333E52,
    disabled: 0x242B37,
    disabled_ink: 0x64748B,
    success: 0x4ADE80,
    error: 0xF87171,
};

impl Palette {
    pub fn for_dark(dark: bool) -> Self {
        if dark { DARK_PALETTE } else { LIGHT_PALETTE }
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
