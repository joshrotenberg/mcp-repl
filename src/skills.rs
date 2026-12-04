//! The bundled guides. The plugin installs the overview, which points to the rest.

use clap::Subcommand;

pub(crate) const OVERVIEW: &str = include_str!("skills/overview.md");
pub(crate) const SESSION_DRIVER: &str = include_str!("skills/session_driver.py");

const GUIDES: [(&str, &str); 4] = [
    ("overview", OVERVIEW),
    ("results", include_str!("skills/results.md")),
    ("sessions", include_str!("skills/sessions.md")),
    (
        "configure",
        concat!(
            include_str!("skills/configure.md"),
            "\n```toml\n",
            include_str!("../config.example.toml"),
            "```\n"
        ),
    ),
];

#[derive(Subcommand)]
pub(crate) enum SkillsCommand {
    /// List the guides.
    List,
    /// Print one guide.
    Show {
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(GUIDES.map(|(name, _)| name)))]
        name: String,
    },
}

pub(crate) fn run(command: SkillsCommand) {
    match command {
        SkillsCommand::List => {
            for (name, text) in GUIDES {
                let description = text
                    .lines()
                    .find_map(|line| line.strip_prefix("description: "))
                    .unwrap_or_default();
                println!("{name}\t{description}");
            }
        }
        SkillsCommand::Show { name } => {
            let (_, text) = GUIDES
                .iter()
                .find(|(guide, _)| *guide == name)
                .expect("clap accepts only known guides");
            print!("{text}");
        }
    }
}
