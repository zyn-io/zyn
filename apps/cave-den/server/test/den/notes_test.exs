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

  test "versions made within one hour: the newest :note_versions are kept" do
    Application.put_env(:den, :limits, %{note_versions: 3})
    for v <- 0..4, do: {:ok, _} = Den.Notes.put(@id, @w, v, "v#{v}")
    assert [5, 4, 3] = Enum.map(Den.Notes.versions(@id), & &1.version)
    assert :error = Den.Notes.get(@id, 1)
  end

  test "beyond the newest :note_versions, the newest of each hour (48 h) and of each day (90 days) are kept" do
    Application.put_env(:den, :limits, %{note_versions: 3})
    now = Den.Rooms.now()
    day = DateTime.new!(Date.add(DateTime.to_date(now), -30), ~T[00:00:00])
    hour = %{DateTime.add(now, -20, :hour) | minute: 0, second: 0}

    made = [
      {1, DateTime.add(now, -200, :day)},
      {2, DateTime.add(day, 1, :hour)},
      {3, DateTime.add(day, 3, :hour)},
      {4, DateTime.add(hour, 5, :minute)},
      {5, DateTime.add(hour, 30, :minute)},
      {6, DateTime.add(now, -3, :hour)},
      {7, now},
      {8, now}
    ]

    Den.Repo.insert_all("notes", [%{id: @id, version: 8, write_hash: :crypto.hash(:sha256, @w) |> Base.encode16(case: :lower), updated_at: now}])
    Den.Repo.insert_all("note_versions", for({v, t} <- made, do: %{id: @id, version: v, bytes: "v#{v}", size: 2, made_at: t}))
    assert {:ok, 9} = Den.Notes.put(@id, @w, 8, "v9")
    # 9, 8, 7 the newest; 6 and 5 the last of their hours; 3 the last of its day.
    assert [9, 8, 7, 6, 5, 3] = Enum.map(Den.Notes.versions(@id), & &1.version)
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

  test "delete with a version removes the item only while it is at that version" do
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    {:ok, 2} = Den.Notes.put(@id, @w, 1, "b")
    assert {:error, :conflict, 2} = Den.Notes.delete(@id, @w, 1)
    assert {:ok, %{version: 2}} = Den.Notes.get(@id, :latest)
    assert {:error, :forbidden} = Den.Notes.delete(@id, String.duplicate("02", 32), 2)
    assert :ok = Den.Notes.delete(@id, @w, 2)
    assert :error = Den.Notes.get(@id, :latest)
    # One not there is fine, whatever version is named; nil checks none.
    assert :ok = Den.Notes.delete(@id, @w, 5)
    {:ok, 1} = Den.Notes.put(@id, @w, 0, "a")
    assert :ok = Den.Notes.delete(@id, @w, nil)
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
