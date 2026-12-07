<script lang="ts">
  // What a pane does with its file tabs, and no more: it keys each editor's
  // component by tab id and hands it the tab object the shown layout holds,
  // which is the draft's while Hybrid Nav is up, with the editor hidden
  // there. A test mounts this to drive the real editor component through
  // the mode's ends.
  import FileEditorTab from "../components/FileEditorTab.svelte";
  import { activeLayout, allPaneTabs, paneMode, type FileTab } from "../state/tabs.svelte";

  const fileTabs = $derived(
    Object.values(activeLayout().nodes)
      .flatMap((node) => (node.kind === "leaf" ? allPaneTabs(node) : []))
      .filter((t): t is FileTab => t.kind === "file"),
  );
</script>

{#each fileTabs as t (t.id)}
  <div data-tab={t.id}>
    <FileEditorTab tab={t} active={!paneMode.active} focused={false} />
  </div>
{/each}
