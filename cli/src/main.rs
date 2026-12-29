//! `classroom-sync` — download Google Classroom for offline use (the Python CLI's flags).
//! The download method comes from CLASSROOM_SYNC_MODE (default auto).

use classroom_core::{Error, Options, Stop, Syncer, auth, google, paths};
use std::path::PathBuf;
use std::sync::Arc;

const HELP: &str = "usage: classroom-sync [-h] [-o OUTPUT] [-c COURSE] [--export {office,pdf}] [--announcements]
                      [--include-archived] [--no-date-prefix] [--dry-run]

Download Google Classroom for offline use.

options:
  -h, --help            show this help message and exit
  -o, --output OUTPUT
  -c, --course COURSE   course name contains (repeatable)
  --export {office,pdf}
  --announcements
  --include-archived
  --no-date-prefix
  --dry-run";

#[derive(Default, Debug, PartialEq)]
struct Args {
    output: Option<PathBuf>,
    course: Vec<String>,
    export: Option<String>,
    announcements: bool,
    include_archived: bool,
    no_date_prefix: bool,
    dry_run: bool,
}

fn parse(argv: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = argv.into_iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| inline.clone().or_else(|| it.next()).ok_or(format!("argument {name}: expected one argument"));
        match flag.as_str() {
            "-h" | "--help" => return Err(HELP.into()),
            "-o" | "--output" => a.output = Some(PathBuf::from(value("-o/--output")?)),
            "-c" | "--course" => a.course.push(value("-c/--course")?),
            "--export" => {
                let v = value("--export")?;
                if v != "office" && v != "pdf" {
                    return Err(format!("argument --export: invalid choice: '{v}' (choose from 'office', 'pdf')"));
                }
                a.export = Some(v);
            }
            "--announcements" => a.announcements = true,
            "--include-archived" => a.include_archived = true,
            "--no-date-prefix" => a.no_date_prefix = true,
            "--dry-run" => a.dry_run = true,
            other => return Err(format!("{HELP}\nclassroom-sync: error: unrecognized arguments: {other}")),
        }
    }
    Ok(a)
}

fn run(a: Args) -> Result<(), Error> {
    let session = auth::get_credentials(true, &auth::TokenStore::default(), google::agent(), &Stop::new())?;
    let g = google::Google::new(session);
    let mut courses = google::list_courses(&g, a.include_archived)?;
    if !a.course.is_empty() {
        let want: Vec<String> = a.course.iter().map(|c| c.to_lowercase()).collect();
        courses.retain(|c| want.iter().any(|w| c.name.to_lowercase().contains(w)));
    }
    let o = Options {
        export: a.export.unwrap_or_else(|| "office".into()),
        announcements: a.announcements,
        date_prefix: !a.no_date_prefix,
        dry_run: a.dry_run,
        email: google::account_email(&g),
        ..Options::default()
    };
    let root = a.output.unwrap_or_else(paths::default_output_dir);
    let stats = Syncer::new(&g, root, o).log(Arc::new(|s| println!("{s}"))).browser(&cdp::Cdp).run(&courses)?;
    println!("{stats}");
    Ok(())
}

fn main() {
    paths::load_dotenv();
    let args = match parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(msg) => {
            let help = msg == HELP;
            if help { println!("{msg}") } else { eprintln!("{msg}") }
            std::process::exit(if help { 0 } else { 2 });
        }
    };
    if let Err(e) = run(args) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Args, String> {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn flags_like_argparse() {
        let a = p(&["-o", "X", "-c", "cse", "--course=mkt", "--export", "pdf", "--announcements",
                    "--include-archived", "--no-date-prefix", "--dry-run"]).unwrap();
        assert_eq!(a, Args { output: Some("X".into()), course: vec!["cse".into(), "mkt".into()], export: Some("pdf".into()),
                             announcements: true, include_archived: true, no_date_prefix: true, dry_run: true });
        assert!(p(&["--export", "doc"]).unwrap_err().contains("invalid choice"));
        assert!(p(&["--bogus"]).unwrap_err().contains("unrecognized"));
        assert!(p(&["-o"]).is_err());
        assert_eq!(p(&["--help"]).unwrap_err(), HELP);
    }
}
