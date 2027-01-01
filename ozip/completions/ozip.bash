# bash completion for ozip
_ozip() {
  local cur="${COMP_WORDS[COMP_CWORD]}"
  local prev="${COMP_WORDS[COMP_CWORD-1]}"
  local commands="c x t l verify convert parity repair profile metadata --list-codecs --formats --help"
  local codecs="xz zstd gzip bzip2 bzip3 lzip lzma"
  if [[ "$prev" == "-f" ]]; then
    COMPREPLY=( $(compgen -W "tar tar.gz tar.bz2 tar.xz tar.zst zip cpio 7z rpm iso rar5" -- "$cur") )
    return
  fi
  if [[ $COMP_CWORD -eq 1 ]]; then
    COMPREPLY=( $(compgen -W "$commands $codecs" -- "$cur") )
  else
    COMPREPLY=( $(compgen -f -- "$cur") )
  fi
}
complete -F _ozip ozip
