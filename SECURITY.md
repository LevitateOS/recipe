# Security policy

Recipe is the package manager of LevitateOS and AcornOS, and it is distributed on
its own as the `recipe-pm` package for other Linux distributions. Its source and
its security reports are in https://github.com/LevitateOS/recipe.

## Supported versions

The newest `recipe-pm` release is supported. Older releases get no fixes: a fix
ships in a new release, so upgrade to the newest release to receive it.
`recipe --version` prints the version to report.

Recipe's own code, its recipe format and the sandbox it runs recipes in are in
scope. A vulnerability in a program that a recipe installs belongs to that
program's maintainers; report it to them.

## Reporting a vulnerability

Report it privately, in one of two ways:

- GitHub's private vulnerability reporting for LevitateOS/recipe: open the
  **Security** tab of https://github.com/LevitateOS/recipe and choose
  **Report a vulnerability**
  (https://github.com/LevitateOS/recipe/security/advisories/new). This needs a
  GitHub account. If the tab has no **Report a vulnerability** button, use the
  e-mail address below.
- E-mail to security@levitateos.org. No account is needed.

Please do not open a public issue or start a public discussion for a security
problem; report it privately first.

Include:

- the Recipe version (`recipe --version`) and how it was installed (distribution
  package, tarball, or the install script);
- the operating system and its version;
- the recipe that ran: its path or catalog name, and the file itself when it is
  not from the official catalog;
- what you did, what you expected, what happened, and the smallest steps that
  reproduce it;
- for a download that did not match its recorded digest, which file and what you
  compared;
- for a report about the sandbox, which program ran and whether it ran in a
  Ginux domain or as a confined host process.

We read every report and answer it, usually within a few days. We make no
promise about how long a fix takes; a fix ships as a new release.
