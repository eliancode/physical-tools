//! Prints the card's pages for a result file as a JSON list, to look at a result in the viewer by hand.
//!
//! `cargo run -p physical-sim-results --example pages -- <file> [<array>[:<component>]] [--deform <array>]
//! [--section x|y|z=<value>]`

use physical_sim_results::{Component, FieldRequest, Plane, Request, convert, pages};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut req = Request::new(args.next().ok_or("give a result file")?);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--deform" => req.deform = args.next(),
            "--section" => {
                let s = args.next().ok_or("--section x=<value>")?;
                let (axis, at) = s.split_once('=').ok_or("--section x=<value>")?;
                let k = "xyz".find(axis).ok_or("axis x, y or z")?;
                let mut origin = [0.0; 3];
                let mut normal = [0.0; 3];
                origin[k] = at.parse()?;
                normal[k] = 1.0;
                req.sections.push(Plane { origin, normal });
            }
            field => {
                let (name, comp) = field.split_once(':').unwrap_or((field, "auto"));
                let mut f = FieldRequest::new(name);
                f.component = match comp {
                    "auto" => Component::Auto,
                    "magnitude" => Component::Magnitude,
                    "von_mises" => Component::VonMises,
                    "max_principal" => Component::MaxPrincipal,
                    "min_principal" => Component::MinPrincipal,
                    i => Component::Index(i.parse()?),
                };
                req.fields.push(f);
            }
        }
    }
    let r = convert(&req)?;
    println!("{}", serde_json::to_string(&pages(&r))?);
    Ok(())
}
