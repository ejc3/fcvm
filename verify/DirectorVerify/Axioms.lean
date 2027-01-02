import Lean
import DirectorVerify.Spec
import DirectorVerify.Proofs
import DirectorVerify.Breaks
import DirectorVerify.Table

/-!
# What each theorem rests on, and the table

The same sweep as `DirectorVerify/Axioms.lean`: Lean's three axioms and nothing else, and for every rule
a run that ends badly without it. Then the check that `table.fnv`, which the Rust test compares the
real director with, is this model's.
-/

open Lean Elab Command in
elab "#check_director_axioms" : command => do
  let env ← getEnv
  let allowed : List Name := [``propext, ``Quot.sound, ``Classical.choice]
  let lib : Name := `DirectorVerify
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
  let must : List Name := [`Director.good, `Director.alone, `Director.comes_back,
    `Director.decide_restores, `Director.decide_waits, `Director.decide_gives_up]
  if must.any (!theorems.contains ·) then
    throwError "the axiom sweep found {theorems.size} theorems in {lib} and not the ones it must"
  -- and for every rule there is, a run that ends badly without that rule
  for field in getStructureFields env `Director.Rules do
    let proof := mkIdent (`Director ++ Name.mkSimple s!"breaks_{field}")
    elabCommand (← `(example : Director.Broken { $(mkIdent field):ident := false } := $proof))
  if !bad.isEmpty then
    throwError "declarations resting on more than Lean's three axioms:\n{"\n".intercalate bad.toList}"

#guard Director.Table.digest == include_str "table.fnv"

-- The sweep, last: everything above is looked at. Nothing goes below this line.
#check_director_axioms
