$( Lukasiewicz's axioms and modus ponens, labelled as in set.mm. $)
ax-1 $a |- ( ph -> ( ps -> ph ) ) $.
ax-2 $a |- ( ( ph -> ( ps -> ch ) ) -> ( ( ph -> ps ) -> ( ph -> ch ) ) ) $.
ax-3 $a |- ( ( -. ph -> -. ps ) -> ( ps -> ph ) ) $.
${
  min $e |- ph $.
  maj $e |- ( ph -> ps ) $.
  ax-mp $a |- ps $.
$}
$( Candidate edit: syllogism as an axiom. Its certificate proves it from the axioms above. $)
${
  ax-syl.1 $e |- ( ph -> ps ) $.
  ax-syl.2 $e |- ( ps -> ch ) $.
  ax-syl $a |- ( ph -> ch ) $.
$}
