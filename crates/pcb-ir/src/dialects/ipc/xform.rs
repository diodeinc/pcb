//! How IPC-2581 places things: an Xform at a location, and a StepRepeat's
//! child about its Datum.

use ipc2581::types::Xform;
use ipc2581::types::ecad::{Datum, StepRepeat};

use crate::geom::{Affine2, Mirror, Point};

#[derive(Debug, Clone, Copy)]
pub(crate) struct IpcPlacement {
    pub(crate) center: Point,
    pub(crate) xform: Xform,
    pub(crate) transform: Affine2,
}

pub(crate) fn ipc_placement(location: Point, xform: Option<Xform>) -> IpcPlacement {
    let xform = xform.unwrap_or_default();
    let mut transform = Affine2::placement(location, xform.rotation, Mirror::NONE, xform.scale);
    // IPC-2581C 3.3 mirrors X after rotation, before board-space translation.
    if xform.mirror {
        transform.m00 = -transform.m00;
        transform.m01 = -transform.m01;
    }
    let center = transform.transform_point(Point::new(xform.x_offset, xform.y_offset));
    transform.m02 = center.x;
    transform.m12 = center.y;

    IpcPlacement {
        center,
        xform,
        transform,
    }
}

/// Placement of one StepRepeat instance in its parent step, given the
/// repeated child step's Datum.
///
/// A Step's Datum is its point of origin, and x/y plus the grid pitch say
/// where that point goes (IPC-2581C 8.2.3.3 and 8.2.3.5, as in ODB++
/// step-and-repeat): the child turns and mirrors about its datum.
pub(crate) fn step_repeat_transform(
    child_datum: Option<Datum>,
    repeat: &StepRepeat,
    ix: u32,
    iy: u32,
) -> Affine2 {
    let datum = child_datum.unwrap_or(Datum { x: 0.0, y: 0.0 });
    ipc_placement(
        Point::new(
            repeat.x + ix as f64 * repeat.dx,
            repeat.y + iy as f64 * repeat.dy,
        ),
        Some(Xform {
            rotation: repeat.angle,
            mirror: repeat.mirror,
            x_offset: -datum.x,
            y_offset: -datum.y,
            ..Xform::default()
        }),
    )
    .transform
}
