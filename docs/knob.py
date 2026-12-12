"""Example volume knob, in mm. Print face down, with the D socket opening up."""

from build123d import Align, Box, Cylinder, PolarLocations, Pos, chamfer

DIAMETER = 32
HEIGHT = 16
FLUTES = 36
SHAFT = 6
ACROSS_FLAT = 4.5  # flat to opposite edge of shaft
DEPTH = 12
CLEARANCE = 0.1  # per side; test the fit on your printer

base = (Align.CENTER, Align.CENTER, Align.MIN)
body = Cylinder(DIAMETER / 2, HEIGHT, align=base)
body = chamfer(body.edges(), length=1)
grip = PolarLocations(DIAMETER / 2 + 0.2, FLUTES) * Cylinder(1, HEIGHT, align=base)

# Clip the circular bore at the shaft's flat so the knob transmits rotation.
radius = SHAFT / 2 + CLEARANCE
flat = ACROSS_FLAT - SHAFT / 2 + CLEARANCE
socket = Cylinder(radius, DEPTH, align=base) & Pos(0, flat - radius, 0) * Box(
    2 * radius, 2 * radius, DEPTH, align=base
)
pointer = Pos(0, 10, 0) * Box(1.2, 8, 0.8, align=base)
result = body - grip - pointer - Pos(0, 0, HEIGHT - DEPTH) * socket
