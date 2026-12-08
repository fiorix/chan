<script lang="ts">
  // What the window does with its file tabs, and no more: each pane of the
  // shown layout draws its own tabs, keys each editor's component by tab id
  // and hands it the tab object that pane holds. The shown layout is the
  // draft's while Hybrid Nav is up, with the editors hidden there. A tab that
  // goes to another pane is drawn by that pane, so its editor is mounted
  // again, as a move in the layout and a swap in the draft do in the app. A
  // test mounts this to drive the real editor component through moves and
  // through the mode's ends.
  import FileEditorTab from "../components/FileEditorTab.svelte";
  import { activeLayout, allPaneTabs, paneMode, type FileTab, type LeafNode } from "../state/tabs.svelte";

  const panes = $derived(
    Object.values(activeLayout().nodes).filter((node): node is LeafNode => node.kind === "leaf"),
  );
  const fileTabs = (pane: LeafNode): FileTab[] => allPaneTabs(pane).filter((t): t is FileTab => t.kind === "file");
</script>

{#each panes as pane (pane.id)}
  <div data-pane={pane.id}>
    {#each fileTabs(pane) as t (t.id)}
      <div data-tab={t.id}>
        <FileEditorTab tab={t} active={!paneMode.active} focused={false} />
      </div>
    {/each}
  </div>
{/each}
