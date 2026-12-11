kind: additive

Read-only query `folder{path}` (DESIGN.md §27.5, §25.1): what screen 0 needs before
`phase0_start` to show the folder line and, for a folder with files but no git, the
`[1] git init [2] subfolder [3] cancel` choice. The answer is `FolderInfo`; a folder inside or
above orch's state or settings root is `kind = refused`. `QUERIES` gains `folder`.
