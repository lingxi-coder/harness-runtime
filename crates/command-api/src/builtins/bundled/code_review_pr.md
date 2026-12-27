That target is GitHub pull request {{id}}, and its own diff is this review's scope. Get the diff with this command, run alone, with nothing chained, piped or redirected:

```
{{command}}
```

It replaces every `git diff` command that the instructions below give for gathering the diff. This checkout may be on another branch{{remote}}, and must stay as it is: before you lean on a file here for context, check that it already has the diff's added lines, and where it does not, judge from the diff alone and report nothing from that file. If you start subagents, give each one the diff itself and this warning: they see none of this.{{fix}}

Some sessions have a gh with no `pr diff` command, or refuse the GraphQL request that it makes. Only if the command fails with an error that says so, run this in its place, alone too:

```
gh api repos/{{repo}}/pulls/{{number}} -H 'Accept: application/vnd.github.diff'
```

If that leaves you without the diff, because a command was refused or failed, {{fallback}}

Use the quoted words only where you could not read the diff. Where you did read it, leave them out altogether.
