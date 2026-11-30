$( Certificate for adding ax-syl: proofs under the current axioms only. $)
${
  a1i.1 $e |- ph $.
  a1i $p |- ( ps -> ph ) $= wph wps wph wi a1i.1 wph wps ax-1 ax-mp $.
$}
${
  syl.1 $e |- ( ph -> ps ) $.
  syl.2 $e |- ( ps -> ch ) $.
  ax-syl $p |- ( ph -> ch ) $=
    wph wps wi wph wch wi syl.1
    wph wps wch wi wi wph wps wi wph wch wi wi
    wps wch wi wph syl.2 a1i
    wph wps wch ax-2
    ax-mp ax-mp $.
$}
