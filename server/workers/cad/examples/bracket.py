"""L-bracket: a foot and an upright, 3 mm thick, with two mounting holes in the foot and a filleted inner corner.

Coordinates: the outer corner sits at the origin, X along the foot, Y across the width, Z up the upright. All in mm.
"""

from build123d import Align, Axis, BuildPart, Box, Cylinder, Locations, Mode, fillet

FOOT_LENGTH = 40.0  # X
WIDTH = 20.0  # Y
UPRIGHT_HEIGHT = 30.0  # Z
THICKNESS = 3.0
HOLE_DIAMETER = 3.4
HOLE_X = (10.0, 35.0)  # hole centres along X, centred across Y
FILLET_RADIUS = 2.0

with BuildPart() as bracket:
    Box(FOOT_LENGTH, WIDTH, THICKNESS, align=(Align.MIN, Align.MIN, Align.MIN))
    Box(THICKNESS, WIDTH, UPRIGHT_HEIGHT, align=(Align.MIN, Align.MIN, Align.MIN))
    inner_corner = bracket.edges().filter_by_position(Axis.X, THICKNESS - 0.01, THICKNESS + 0.01).filter_by_position(
        Axis.Z, THICKNESS - 0.01, THICKNESS + 0.01
    )
    fillet(inner_corner, FILLET_RADIUS)
    with Locations(*[(x, WIDTH / 2, THICKNESS / 2) for x in HOLE_X]):
        Cylinder(HOLE_DIAMETER / 2, THICKNESS, mode=Mode.SUBTRACT)

result = bracket.part
