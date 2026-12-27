# @layerfs/skills

Installs the LayerFS skills into a project, so Claude Code or an
agents-convention runner finds them:

- [`develop-in-layerfs`](../../skills/develop-in-layerfs/SKILL.md): developing
  a project inside LayerFS;
- [`contribute-to-layerfs`](../../skills/contribute-to-layerfs/SKILL.md):
  issues and pull requests with evidence from the call log;
- [`maintain-layerfs`](../../skills/maintain-layerfs/SKILL.md): reviewing and
  landing a pull request.

They link to each other as sibling folders, so the three are always
installed, updated and removed together.

`maintain-layerfs` was called `review-layerfs` until 2026-12-27. If a project has the
old one, run `install`, then delete its `review-layerfs` folders yourself: the
installer no longer knows them.

Node 22 or newer, the standard library only, no network at run time.

> **Status:** Current. LayerFS 2.0. The package is the installer; the skills
> themselves live in `skills/` and are the repository's copies.

## Install formats

Two project-level formats, and no other. Each skill gets its own folder:

| `--agent` | Folders |
| --- | --- |
| `claude` | `.claude/skills/develop-in-layerfs/`, `.claude/skills/contribute-to-layerfs/`, `.claude/skills/maintain-layerfs/` |
| `agents` | `.agents/skills/develop-in-layerfs/`, `.agents/skills/contribute-to-layerfs/`, `.agents/skills/maintain-layerfs/` |

Both are below the project root. There is no user-home install and no Codex,
Pi or Cursor target. `--agent` may be repeated; the default is both.

## Commands

```bash
npx @layerfs/skills install                  # both formats, in this repository
npx @layerfs/skills install --project ../app --agent claude
npx @layerfs/skills list --project ../app
npx @layerfs/skills update --project ../app
npx @layerfs/skills uninstall --project ../app
```

| Command | What it does |
| --- | --- |
| `install` | writes each whole skill, and its install record, into each selected format |
| `list` | says for each skill in each format whether it is missing, up to date, outdated or changed, and prints the differing paths |
| `update` | brings copies the user did not edit up to the version this package ships; it never creates a missing install |
| `uninstall` | removes the install, its record included |

`install`, `update` and `uninstall` print every path they wrote or removed, and
the absolute folder they acted in.

## Options

| Option | Meaning |
| --- | --- |
| `--project DIR` | the project root. Default: the current git repository (its top level, also from a subfolder), or the current folder outside one |
| `--agent claude\|agents` | install one format; repeat for both. Default: both |
| `--force` | replace or remove a folder that changed since it was installed |
| `-h`, `--help` | the usage text |

Exit status: `0` done or nothing to do, `1` a folder was kept, `2` a wrong
command line.

## A folder the user changed

The installer writes `.layerfs-skills.json` at the root of an installed folder:
the package version and the SHA-256 of every file it wrote. That record is how
a user's change is told apart from an older copy of the skill.

- **A clean install** (matching the record) is updated in place: changed files
  are written, files the new version does not ship are removed.
- **A changed folder** (an edited, added or deleted file) is never overwritten
  or removed. `list` prints `~`, `+` and `-` paths for what differs, and
  `install`, `update` and `uninstall` keep the folder and exit `1`. `--force`
  replaces it with the shipped copy, user additions included, or removes it.

## The carried skill

`npm pack` runs `scripts/build-skill.mjs`, which copies
`skills/develop-in-layerfs`, `skills/contribute-to-layerfs` and
`skills/maintain-layerfs` from the repository into `skill/<name>` before the tarball is written. `skill/` is
git-ignored, so the repository keeps three copies of each skill, not four.
`npm run build:skill` performs the copy for a local checkout; `--to` names
another folder called `skill`. The installer looks for the packaged copies
first and falls back to the repository's `skills/<name>`, so the command also
works from a checkout that has not been built.

## Tests

```bash
node --test api/skills/test/*.test.mjs
```

The installer tests build their own temporary project and drive the command:

```bash
node --test api/skills/test/installer.test.mjs
```

They cover `install`, `list`, `update`, `uninstall` of the skills, that
`contribute-to-layerfs` and `maintain-layerfs` find the skills they link to
beside them once installed,
the changed-folder refusal for all three write commands, `--force`,
one-format installs, the current-repository default, and bad command lines.
The package tests check the metadata, the licence, the git-ignored build copy,
and that the build step copies the repository skills and refuses to
overwrite them.
