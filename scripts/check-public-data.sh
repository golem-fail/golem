#!/usr/bin/env bash
# Keeps private domains and addresses out of what golem publishes: added
# lines, commit messages, author / committer / sign-off emails, and PR text.
#
# - A domain (in a URL, an email address, a bare host name, or a reverse-DNS
#   identifier such as `com.example.app`) must be on the allowlist,
#   .github/allowed-domains.txt. Words such as company or app names can't be
#   told from ordinary words here; a private denylist (below) covers those.
# - Author, committer and Signed-off-by addresses must be GitHub no-reply
#   addresses. A Co-authored-by trailer is neither required nor checked as an
#   identity; its address goes through the domain rule, and the allowlist's
#   [agent-coauthors] section allows coding agents' addresses there.
# - A private denylist, one term per line, read from $GOLEM_DENYLIST or
#   ~/.config/golem/denylist when it exists: terms that must never appear,
#   kept out of the public repo. The pre-push hook uses it; CI has none.
#
# Usage:
#   check-public-data.sh range <base> <head>   added lines and commits in base..head
#   check-public-data.sh text <label>          text on stdin (a PR title or body)
#
# Backs a required status check and the pre-push hook; tested by
# scripts/tests/public-data-check.test.sh through `cargo t`.
#
# Exit 0 = clean, 1 = something to fix (each finding on stderr).

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ALLOWLIST="${ALLOWLIST:-$REPO_ROOT/.github/allowed-domains.txt}"

# Lock files name package registries and sources, not anything of ours; the
# allowlist file names every allowed domain by design.
SKIPPED_PATHS='(^|/)(Cargo\.lock|package-lock\.json|yarn\.lock|pnpm-lock\.yaml|bun\.lockb?|Podfile\.lock|Gemfile\.lock)$|^\.github/allowed-domains\.txt$'

# Prints each finding as `<where>: <token> (<domain>)`. Reads the text on
# stdin; $1 names where it came from.
#
# Perl, not grep: the patterns need look-arounds, which BSD grep (macOS) lacks.
find_domains() {
  local where="$1"
  ALLOWLIST="$ALLOWLIST" WHERE="$where" perl -CSD -ne '
    BEGIN {
      my ($section, @domains, %agents) = ("");
      open(my $fh, "<", $ENV{ALLOWLIST}) or die "cannot read $ENV{ALLOWLIST}: $!\n";
      while (my $l = <$fh>) {
        $l =~ s/#.*//; $l =~ s/^\s+|\s+$//g;
        next if $l eq "";
        if ($l =~ /^\[(.+)\]$/) { $section = $1; next }
        if ($section eq "agent-coauthors") { $agents{lc $l} = 1 }
        else { (my $d = lc $l) =~ s/^\*\.//; push @domains, $d }
      }
      our @DOMAINS = @domains; our %AGENTS = %agents;
      # Only these prefixes read as reverse-DNS: `app.config`, `dev.zed` and
      # `jp.states` are as often code as identifiers.
      our $TLD = qr/com|net|org|io/;
      # An "address" whose last part is a file extension is a file name
      # (`icon@2x.png`).
      our $FILE_EXT = qr/png|jpe?g|gif|svg|webp|pdf|json|js|ts|rs|toml|md|txt|lock|plist|xml|ya?ml|swift|kt|dart|java|gradle|html|css|sh/i;
      sub allowed {
        my $d = lc shift;
        for my $a (@main::DOMAINS) { return 1 if $d eq $a || $d =~ /\.\Q$a\E$/ }
        return 0;
      }
    }
    my $line = $_;
    # A coding agent named in a Co-authored-by trailer.
    if ($line =~ /^\s*co-authored-by:.*<([^>]+)>/i && $main::AGENTS{lc $1}) { next }
    my %seen;
    my @found;
    while ($line =~ /([A-Za-z0-9._%+{}\$-]+@((?:[A-Za-z0-9-]+\.)+([A-Za-z]{2,})))(?![\w.-])/g) {
      push @found, [$1, $2] unless $3 =~ /^(?:$main::FILE_EXT)$/;
    }
    while ($line =~ m{https?://((?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,})}g) { push @found, [$&, $1] }
    # A bare host name: only the common TLDs, so code such as `ctx.dev` or
    # `self.app` is not read as a domain.
    while ($line =~ /(?<![\w.\/@-])((?:[a-z0-9-]+\.)+(?:com|net|org|jp|co|ai|uk|de|fr|cn|kr|tw|fail))(?![\w-]|\.\w)/gi) {
      push @found, [$1, $1];
    }
    # A reverse-DNS identifier, such as an app bundle id or a Java package.
    while ($line =~ /(?<![\w.])($main::TLD)\.([a-z0-9-]+)((?:\.[A-Za-z0-9_-]+)+)(?![\w-])/g) {
      push @found, ["$1.$2$3", "$2.$1"];
    }
    for my $f (@found) {
      my ($token, $domain) = @$f;
      next if $seen{$token}++ || allowed($domain);
      print "$ENV{WHERE}: $token ($domain)\n";
    }
  '
}

# Prints each line of stdin that holds a term from the private denylist.
find_denied() {
  local where="$1" list="${GOLEM_DENYLIST:-$HOME/.config/golem/denylist}"
  [[ -f "$list" ]] || return 0
  local terms
  terms="$(grep -v '^\s*#' "$list" | sed '/^\s*$/d')"
  [[ -n "$terms" ]] || return 0
  grep -iF -- "$terms" | sed "s|^|$where: denylisted term: |" || true
}

# Prints the address when it is not a GitHub no-reply one.
check_identity() {
  local what="$1" email="$2"
  case "$email" in
    *@users.noreply.github.com | noreply@github.com) ;;
    *) printf '%s: %s is not a GitHub no-reply address\n' "$what" "$email" ;;
  esac
}

# The added lines of base..head, each prefixed with its file, skipping
# SKIPPED_PATHS.
added_lines() {
  git diff --no-color --unified=0 "$1" "$2" | awk -v skip="$SKIPPED_PATHS" '
    /^\+\+\+ / { f = substr($0, 7); keep = (f !~ skip); next }
    /^\+/ && keep { print f "\t" substr($0, 2) }
  '
}

scan_range() {
  local base="$1" head="$2" sha subject
  # Per file, so findings name it.
  added_lines "$base" "$head" | while IFS=$'\t' read -r file text; do
    printf '%s\n' "$text" | find_domains "$file"
    printf '%s\n' "$text" | find_denied "$file"
  done
  for sha in $(git rev-list "$base..$head"); do
    subject="commit ${sha:0:8}"
    git show -s --format='%B' "$sha" | find_domains "$subject message"
    git show -s --format='%B' "$sha" | find_denied "$subject message"
    check_identity "$subject author" "$(git show -s --format='%ae' "$sha")"
    check_identity "$subject committer" "$(git show -s --format='%ce' "$sha")"
    git show -s --format='%(trailers:key=Signed-off-by,valueonly)' "$sha" \
      | sed -n 's/.*<\(.*\)>.*/\1/p' | while read -r email; do
          check_identity "$subject Signed-off-by" "$email"
        done
  done
}

check_public_data() {
  local findings
  case "${1:-}" in
    range) findings="$(scan_range "$2" "$3")" ;;
    text)
      local text
      text="$(cat)"
      findings="$(printf '%s\n' "$text" | find_domains "$2"; printf '%s\n' "$text" | find_denied "$2")"
      ;;
    *) echo "usage: $0 range <base> <head> | text <label>" >&2; return 2 ;;
  esac
  [[ -z "$findings" ]] && return 0
  printf '::error::Private data check: these are not on the allowlist\n' >&2
  printf '%s\n' "$findings" | sed 's/^/    /' >&2
  cat >&2 <<'EOF'

Use a reserved name instead (example.com, com.example.app, user@example.com),
or, if the domain is fine to publish, add it to .github/allowed-domains.txt
under the section that says why. Authors and sign-offs need your GitHub
no-reply address: git config user.email <id>+<login>@users.noreply.github.com
EOF
  return 1
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  check_public_data "$@"
fi
