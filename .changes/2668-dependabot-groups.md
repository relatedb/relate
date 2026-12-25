### Notes

- Dependabot opens one pull request per ecosystem and directory for minor and patch updates (a `groups` block on every entry in `.github/dependabot.yml`), so a week's bumps run the full CI matrix once; a major update stays its own pull request. The Java and Go Bolt driver smokes' manifests, which the nightly advisory scan already read, are now covered by Dependabot too.
