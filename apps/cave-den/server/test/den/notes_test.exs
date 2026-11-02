defmodule Den.NotesTest do
  use Den.DataCase

  @id String.duplicate("ab", 32)
  @w String.duplicate("01", 32)

  setup do
    on_exit(fn -> Application.delete_env(:den, :limits) end)
  end

  test "a new item is written at version 1 and read back" do
    assert {:ok, 1} = Den.Notes.put(@id, @w, 0, "sealed")
    assert {:ok, %{version: 1, bytes: "sealed"}} = Den.Notes.get(@id, :latest)
  end

  test "a write must name the version it changes, with the same write secret" do
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    assert {:error, :conflict, 1} = Den.Notes.put(@id, @w, 0, "b")
    assert {:error, :forbidden} = Den.Notes.put(@id, String.duplicate("02", 32), 1, "b")
    assert {:ok, 2} = Den.Notes.put(@id, @w, 1, "b")
    assert {:ok, %{bytes: "a"}} = Den.Notes.get(@id, 1)
  end

  test "malformed ids and secrets are refused" do
    assert {:error, :forbidden} = Den.Notes.put("x", @w, 0, "a")
    assert {:error, :forbidden} = Den.Notes.put(@id, "short", 0, "a")
  end

  test "at most :note_versions are kept, the oldest dropped" do
    Application.put_env(:den, :limits, %{note_versions: 3})
    for v <- 0..4, do: {:ok, _} = Den.Notes.put(@id, @w, v, "v#{v}")
    assert [5, 4, 3] = Enum.map(Den.Notes.versions(@id), & &1.version)
    assert :error = Den.Notes.get(@id, 1)
  end

  test "one version is at most :note_max, the den at most :notes_bytes" do
    Application.put_env(:den, :limits, %{note_max: 4, notes_bytes: 6})
    assert {:error, :size} = Den.Notes.put(@id, @w, 0, "12345")
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "1234")
    assert {:error, :full} = Den.Notes.put(String.duplicate("cd", 32), @w, 0, "123")
  end

  test "delete needs the write secret and removes every version" do
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    assert {:error, :forbidden} = Den.Notes.delete(@id, String.duplicate("02", 32))
    assert :ok = Den.Notes.delete(@id, @w)
    assert :error = Den.Notes.get(@id, :latest)
    assert Den.Notes.total() == 0
  end

  test "latest names only items that exist" do
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    assert Den.Notes.latest([@id, String.duplicate("cd", 32)]) == %{@id => 1}
  end

  test "times come back as DateTimes" do
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    assert {:ok, %{at: %DateTime{}}} = Den.Notes.get(@id, :latest)
    assert [%{at: %DateTime{}}] = Den.Notes.versions(@id)
  end

  test "the sweeper leaves notes alone" do
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    Den.Sweeper.run()
    assert {:ok, _} = Den.Notes.get(@id, :latest)
  end
end
