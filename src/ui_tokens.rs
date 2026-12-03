use windows::Win32::Foundation::COLORREF;

pub const SURFACE_BACKGROUND: COLORREF = COLORREF(0x00FF_FFFF);
pub const BAND_BACKGROUND: COLORREF = COLORREF(0x00F0_F0F0);
pub const DIVIDER_LINE: COLORREF = COLORREF(0x00DF_DFDF);
pub const HEADING_TEXT: COLORREF = COLORREF(0x0099_3300);

pub const BASE_DPI: i32 = 96;
pub const POINTS_PER_INCH: i32 = 72;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontSpec {
    pub pt: i32,
    pub face: Option<&'static str>,
}

pub const BODY_FONT: FontSpec = FontSpec { pt: 9, face: None };
pub const HEADING_FONT: FontSpec = FontSpec { pt: 12, face: None };
pub const MONO_FONT: FontSpec = FontSpec {
    pt: 9,
    face: Some("Consolas"),
};

#[must_use]
pub const fn pt_to_lf_height(pt: i32, dpi: i32) -> i32 {
    -((pt * dpi * 2 + POINTS_PER_INCH) / (POINTS_PER_INCH * 2))
}

#[must_use]
pub const fn scale_px(value: i32, dpi: i32) -> i32 {
    (value * dpi + BASE_DPI / 2) / BASE_DPI
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::LOGFONTW;

    #[test]
    fn font_heights_scale_with_dpi() {
        assert_eq!(pt_to_lf_height(BODY_FONT.pt, BASE_DPI), -12);
        assert_eq!(pt_to_lf_height(HEADING_FONT.pt, BASE_DPI), -16);
        assert_eq!(pt_to_lf_height(MONO_FONT.pt, 144), -18);
    }

    #[test]
    fn px_scales_from_base_dpi() {
        assert_eq!(scale_px(16, BASE_DPI), 16);
        assert_eq!(scale_px(16, 144), 24);
    }

    #[test]
    fn mono_face_fits_logfont_buffer() {
        let face = MONO_FONT.face.expect("mono font specifies a face name");
        let max_units = LOGFONTW::default().lfFaceName.len() - 1;
        assert!(face.encode_utf16().count() <= max_units);
    }
}
