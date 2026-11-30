//! `play-console-mcp toolsets` — наборы инструментов и число инструментов в них по уровням
//! доступа.
//!
//! Считаются инструменты, которые сервер регистрирует: операции (в том числе загрузка и
//! скачивание файлов) и составные инструменты набора. Ни профиль, ни ключ, ни сеть не нужны:
//! таблица операций встроена в бинарник.

use clap::Args;
use play_console_api::AccessLevel;
use play_console_api::spec::operations;
use play_console_mcp_core::{CompositeTool, available_toolsets, composite};

#[derive(Debug, Args)]
#[command(after_help = "\
READ, WRITE and DESTRUCTIVE count the tools of each access level, including composite tools \
(several API calls, such as bundle_upload or release_status) and tools that upload or \
download files. A read-only profile registers the READ tools of its toolsets, write access \
also the WRITE tools, and destructive access all of them. DEFAULT marks the toolsets enabled \
when nothing is chosen in the settings and toolsets on demand are off. Choose the access and \
toolsets with `play-console-mcp ui` (tab 2, Settings); in HTTP mode, in the HTTP config file. \
`api_search` and `api_request` are always registered and are not counted.")]
pub struct ToolsetsArgs {}

pub fn run(_args: ToolsetsArgs) -> anyhow::Result<()> {
    print!("{}", render(&composite::all()));
    Ok(())
}

fn level(access: AccessLevel) -> usize {
    match access {
        AccessLevel::Read => 0,
        AccessLevel::Write => 1,
        AccessLevel::Destructive => 2,
    }
}

/// Число инструментов набора по уровням доступа: чтение, запись, удаление.
fn counts(slug: &str, composite: &[CompositeTool]) -> [usize; 3] {
    let mut counts = [0; 3];
    let ops = operations()
        .iter()
        .filter(|op| op.toolset == slug)
        .map(|op| op.access);
    let composite = composite
        .iter()
        .filter(|tool| tool.toolset == slug)
        .map(|tool| tool.access);
    for access in ops.chain(composite) {
        counts[level(access)] += 1;
    }
    counts
}

fn render(composite: &[CompositeTool]) -> String {
    let toolsets = available_toolsets();
    let width = toolsets
        .iter()
        .map(|t| t.slug.len())
        .max()
        .unwrap_or(0)
        .max("TOOLSET".len());
    let mut out = format!(
        "{:<width$}  {:>4}  {:>5}  {:>11}  {:<7}  DESCRIPTION\n",
        "TOOLSET", "READ", "WRITE", "DESTRUCTIVE", "DEFAULT"
    );
    let mut total = [0; 3];
    for toolset in &toolsets {
        let [read, write, destructive] = counts(toolset.slug, composite);
        total[0] += read;
        total[1] += write;
        total[2] += destructive;
        out.push_str(&format!(
            "{:<width$}  {read:>4}  {write:>5}  {destructive:>11}  {:<7}  {}\n",
            toolset.slug,
            if toolset.default { "yes" } else { "" },
            toolset.description
        ));
    }
    out.push_str(&format!(
        "{:<width$}  {:>4}  {:>5}  {:>11}\n",
        "total", total[0], total[1], total[2]
    ));
    out
}

#[cfg(test)]
mod tests {
    use play_console_mcp_core::default_toolsets;

    use super::*;

    #[test]
    fn counts_cover_every_registered_tool() {
        let composite = composite::all();
        let total: usize = available_toolsets()
            .iter()
            .map(|t| counts(t.slug, &composite).iter().sum::<usize>())
            .sum();
        assert_eq!(total, operations().len() + composite.len());
        // `bundle_upload` (запись) входит в набор `releases`.
        let without = counts("releases", &[]);
        let with = counts("releases", &composite);
        assert!(with[1] > without[1], "{with:?} {without:?}");

        let text = render(&composite);
        let header = text.lines().next().unwrap();
        assert!(
            header.starts_with("TOOLSET") && header.contains("READ  WRITE  DESTRUCTIVE  DEFAULT"),
            "{header}"
        );
        for slug in default_toolsets() {
            let line = text
                .lines()
                .find(|line| line.split_whitespace().next() == Some(slug))
                .unwrap();
            assert!(line.contains(" yes "), "{line}");
        }
        assert!(text.lines().any(|line| line.starts_with("total")), "{text}");
    }
}
