The `physical` server designs parts in CAD, slices them and prints them on the
person's 3D printer, and tracks filament and the print queue. Use it only when
the person asks for physical work: a part, a print, a simulation (FEA, CFD),
the printer or filament.
Before the first such step in a thread, call `physical_briefing` and follow it.
Otherwise ignore this server.
