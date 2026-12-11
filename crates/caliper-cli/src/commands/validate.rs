//! `caliper validate` subcommand (offline schema, skill, and activation validation).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use caliper_core::{load_spec, spec_name, PlantedTurn};
use caliper_runtime::{
    resolve_skills, undeclared_slash_commands, validate_activates, SkillFetcher,
};
use clap::Args;
use indexmap::IndexMap;

use crate::commands::diagnosis::{render_diagnosis_to, CliError, CommandError, ExitCode};
use crate::reporter::{render_panel, RenderOptions, Style, StyledText};

/// CLI arguments for `caliper validate`.
#[derive(Debug, Clone, Args)]
pub struct ValidateArgs {
    /// Path to .eval.yaml spec file
    pub spec_file: PathBuf,
}

/// Execute `caliper validate` with explicit fetcher, writer, and render options.
pub fn validate_with(
    args: &ValidateArgs,
    fetcher: Option<SkillFetcher>,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode {
    let run_result = (|| -> Result<(), CliError> {
        if !args.spec_file.exists() {
            return Err(CommandError::bad_input(format!(
                "File not found: {}",
                args.spec_file.display()
            ))
            .into());
        }

        let spec = load_spec(&args.spec_file)?;

        // Offline by design: warm caches resolve, uncached git sources are skipped (docs/adr/0016).
        let mut fetcher = fetcher.unwrap_or_else(|| SkillFetcher::new().offline(true));
        let base = args.spec_file.parent().unwrap_or_else(|| Path::new("."));
        let forbid = &spec.sandbox.forbidden_files;

        let refs = resolve_skills(&spec.skills, base, Some(&mut fetcher), forbid)
            .map_err(|exc| CommandError::bad_input_titled(exc.to_string(), "Validation failed"))?;
        validate_activates(&spec.tasks, &refs, fetcher.unresolved.is_empty())
            .map_err(|exc| CommandError::bad_input_titled(exc.to_string(), "Validation failed"))?;

        let named: String = refs
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let mut skills_text = StyledText::empty();
        let uncached_count = fetcher.unresolved.len();
        if uncached_count > 0 {
            let plural = if uncached_count == 1 { "" } else { "s" };
            let uncached = format!("{uncached_count} git source{plural} not cached");
            if !named.is_empty() {
                skills_text.push(format!("{named}, "), Style::Cyan);
            }
            skills_text.push(uncached, Style::Dim);
        } else if !named.is_empty() {
            skills_text.push(named, Style::Cyan);
        } else {
            skills_text.push("(bare agent — no skills)", Style::Cyan);
        }

        let mut notes: Vec<String> = Vec::new();
        if !fetcher.unresolved.is_empty()
            && spec
                .tasks
                .iter()
                .any(|t| t.activates.as_ref().is_some_and(|a| !a.is_empty()))
        {
            notes.push(
                "activates: names not checked — a git source is uncached, so the\n           neighbourhood is not fully known here. `caliper run` checks them."
                    .to_string(),
            );
        } else if fetcher.unresolved.is_empty() {
            let mut planted: IndexMap<String, Vec<PlantedTurn>> = IndexMap::new();
            for task in &spec.tasks {
                if let Some(history) = task.planted_history(base)? {
                    planted.insert(task.name.clone(), history);
                }
            }
            notes.extend(undeclared_slash_commands(&planted, &refs));
        }

        let asserted = spec.tasks.iter().filter(|t| t.activates.is_some()).count();

        let mut body = StyledText::styled(spec_name(&args.spec_file), Style::Bold);
        body.push("\n  skills   ", Style::Default);
        body.append(skills_text);
        body.push("\n  tasks    ", Style::Default);
        body.push(spec.tasks.len().to_string(), Style::Cyan);
        body.push(format!(" ({asserted} asserting activates:)"), Style::Dim);
        body.push("\n  engine   ", Style::Default);
        body.push("chosen at run time (--model / --judge-model)", Style::Dim);

        match spec.user_customizations {
            Some(true) => {
                body.push("\n  ", Style::Default);
                body.push("user", Style::Yellow);
                body.push("     ", Style::Default);
                body.push(
                    "loads the runner's own customizations (user_customizations: true)",
                    Style::Dim,
                );
            }
            Some(false) => {
                body.push("\n  user     ", Style::Default);
                body.push(
                    "isolated from the runner's own customizations (user_customizations: false)",
                    Style::Dim,
                );
            }
            None => {}
        }

        for note in notes {
            body.push("\n  ", Style::Default);
            body.push("note", Style::Yellow);
            body.push("     ", Style::Default);
            body.push(note, Style::Dim);
        }

        let check = if opts.unicode { "✓" } else { "OK" };
        let title = StyledText::styled(format!(" {check} Spec is valid "), Style::BoldGreen);
        let _ = writeln!(
            out,
            "{}",
            render_panel(&body, Some(&title), Style::Green, opts)
        );
        Ok(())
    })();

    match run_result {
        Ok(()) => ExitCode::Ok,
        Err(err) => render_diagnosis_to(&err, out, opts),
    }
}

/// Entrypoint for `caliper validate`.
pub fn validate_cmd(args: &ValidateArgs) -> ExitCode {
    let mut stdout = io::stdout();
    validate_with(args, None, &mut stdout, &RenderOptions::auto())
}
