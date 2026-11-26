//! Colour management: ICC profiles (via `qcms`) and `.vlut` LUTs.

pub mod vlut;

pub use vlut::Vlut;

/// Converts in place an RGBA8 buffer described by an ICC profile to sRGB.
///
/// Without a profile, or if the profile is already sRGB, or if it is unreadable,
/// the pixels are left as they are (assumed sRGB).
pub fn icc_to_srgb_rgba8(pixels: &mut [u8], icc: Option<&[u8]>) {
    let Some(icc) = icc.filter(|p| !p.is_empty()) else {
        return;
    };
    let Some(src) = qcms::Profile::new_from_slice(icc, false) else {
        return;
    };
    if src.is_sRGB() {
        return;
    }
    let dst = qcms::Profile::new_sRGB();
    if let Some(xform) = qcms::Transform::new(&src, &dst, qcms::DataType::RGBA8, qcms::Intent::Perceptual) {
        xform.apply(pixels);
    }
}
