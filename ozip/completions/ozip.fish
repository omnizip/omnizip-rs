# fish completion for ozip
complete -c ozip -f
complete -c ozip -n __fish_use_subcommand -a "c x t l verify convert parity repair profile metadata" -d "ozip command"
complete -c ozip -n __fish_use_subcommand -a "xz zstd gzip bzip2 bzip3 lzip lzma" -d "codec"
complete -c ozip -s f -l format -xa "tar tar.gz tar.bz2 tar.xz tar.zst zip cpio 7z rpm iso rar5" -d "archive format"
complete -c ozip -s C -d "extraction directory"
complete -c ozip -s p -d "archive password"
complete -c ozip -l threads -d "parallel ZIP threads"
complete -c ozip -l volume -d "split volume count"
