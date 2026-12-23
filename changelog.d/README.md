# Unreleased changelog entries

Each file here is one entry for the next release, and the change that makes
the entry true adds the file. Entries used to go at the top of the
Unreleased section in `CHANGELOG.md`, where any two concurrent changes
conflicted however unrelated their code was, so please don't add one there
again: `CHANGELOG.md` holds released versions, and this directory holds
what hasn't been released yet.

## Writing an entry

Name the file for the change, in lowercase letters and digits joined by
hyphens, as in `kvm-waitid-stopped.md`. There's no date, type or diff
number in the name, because a change has no diff number when you write its
entry and the day you write it isn't the day it lands. If another change
has taken the name you wanted, pick a more specific one rather than adding
your entry to their file.

The file holds exactly the text the release will carry, which is one
bullet with everything else indented under it:

```markdown
- `hermit run --example` does the new thing, and the entry says what a
  user can now do or has to do differently, including what still doesn't
  work.
  - A consequence that deserves its own line, such as a recording version
    moving, goes in a sub-bullet.
```

Write for someone deciding whether to take the release. The entries in
`CHANGELOG.md` are the model: they name the flag, backend or call, say what
changed from the guest's side, and admit the limits that remain. A change
no user can observe doesn't need an entry at all, and a fragment shouldn't
claim a version bump, since Hermit's version moves at a release and the
release decides what it moves to.

Run `./scripts/changelog.rs check` before you submit. It names every file
here that isn't a well-formed entry, every entry that appears twice, and
any hand-written entry in the Unreleased section, all in one run.

## Making a release

`./scripts/changelog.rs assemble VERSION` moves these files into a new
`## VERSION` section in `CHANGELOG.md` and deletes exactly the files it
moved. It checks first and changes nothing when the check fails, it refuses
an empty directory, and VERSION has to come after the newest release
already in the file.

That's the mechanical step only. Entries arrive in file-name order, which
means nothing, so the release change still adds the date and availability
prose and puts the entries in the order readers should meet them, as the
0.5.8 section does. An entry that lands while the release change is in
flight simply stays here for the next one.
