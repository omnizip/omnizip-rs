#compdef ozip
_ozip() {
  local -a commands codecs
  commands=(c x t l verify convert parity repair profile metadata)
  codecs=(xz zstd gzip bzip2 bzip3 lzip lzma)
  if (( CURRENT == 2 )); then
    _describe 'command or codec' commands
    _describe 'codec' codecs
  else
    _files
  fi
}
_ozip "$@"
