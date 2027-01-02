import Lean
import MoveVerify.Spec
import MoveVerify.Proofs
import MoveVerify.Breaks
import MoveVerify.Route
import MoveVerify.Depart
import MoveVerify.Table

/-!
# What each theorem rests on, and the table

The same sweep as the other models (`ResumeVerify/Axioms.lean` says what it checks), allowing
Lean's three axioms, `propext`, `Quot.sound` and `Classical.choice` (which core's list lemmas
use), and nothing else: no `sorry`, no added axiom, no `native_decide`. Then the check that
`table.fnv`, which the Rust test compares the real document with, is this model's.
-/

open Lean Elab Command in
elab "#check_move_axioms" : command => do
  let env ← getEnv
  let allowed : List Name := [``propext, ``Quot.sound, ``Classical.choice]
  let lib : Name := `MoveVerify
  -- every source file of the library is imported by this one
  let dir := (System.FilePath.mk (← getFileName)).parent.getD "."
  let here := env.header.mainModule
  let modules := env.header.moduleNames
  for entry in (← dir.readDir) do
    if entry.path.extension == some "lean" then
      let name := lib ++ Name.mkSimple (entry.path.fileStem.getD "")
      unless name == here || modules.contains name do
        throwError "{name} is not imported by {here}: the axiom sweep would not see it"
  -- everything declared in the library's modules
  let decls := env.constants.fold (init := #[]) fun acc name info =>
    match env.getModuleIdxFor? name with
    | some idx => if lib.isPrefixOf modules[idx.toNat]! then acc.push (name, info) else acc
    -- declared in this file, above the sweep
    | none => acc.push (name, info)
  let mut bad : Array String := #[]
  let mut theorems : Array Name := #[]
  for (name, info) in decls do
    match info with
    | .axiomInfo _ => bad := bad.push s!"{name} is an axiom"
    | .thmInfo _ | .defnInfo _ | .opaqueInfo _ =>
      if info matches .thmInfo _ then theorems := theorems.push name
      let axioms ← collectAxioms name
      let extra := axioms.toList.filter (!allowed.contains ·)
      if !extra.isEmpty then bad := bad.push s!"{name} depends on {extra}"
    | _ => pure ()
  let must : List Name := [`Move.good, `Move.keeps, `Move.move_works, `Move.answer_again,
    `Move.settles, `Move.lost_for_good, `Move.a_claim_can_be_wasted, `Route.reached, `Route.symmetric,
    `Route.breaks_alike, `Route.breaks_stale, `Route.breaks_switched, `Route.breaks_shared, `Depart.good,
    `Depart.gets_there]
  if must.any (!theorems.contains ·) then
    throwError "the axiom sweep found {theorems.size} theorems in {lib} and not the ones it must"
  -- and for every rule there is, a run that ends badly without that rule
  for field in getStructureFields env `Move.Rules do
    let proof := mkIdent (`Move ++ Name.mkSimple s!"breaks_{field}")
    elabCommand (← `(example : Move.Broken { $(mkIdent field):ident := false } := $proof))
  for field in getStructureFields env `Depart.Rules do
    let proof := mkIdent (`Depart ++ Name.mkSimple s!"breaks_{field}")
    elabCommand (← `(example : Depart.Broken { $(mkIdent field):ident := false } := $proof))
  if !bad.isEmpty then
    throwError "declarations resting on more than Lean's three axioms:\n{"\n".intercalate bad.toList}"

#guard Move.Table.digest == include_str "table.fnv"

-- The sweep, last: everything above is looked at. Nothing goes below this line.
#check_move_axioms
