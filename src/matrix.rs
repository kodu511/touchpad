//! Undoes the perspective of the settings window and the switcher.

/// The inverse of a 3 by 3 matrix with these columns, as rows, but without
/// dividing by the determinant.
pub fn adjugate([a, b, c]: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let cross = |u: [f32; 3], v: [f32; 3]| {
        [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ]
    };
    [cross(b, c), cross(c, a), cross(a, b)]
}
