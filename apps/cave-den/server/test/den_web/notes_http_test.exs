defmodule DenWeb.NotesHttpTest do
  use DenWeb.ConnCase, async: false

  @id String.duplicate("ab", 32)
  @other String.duplicate("cd", 32)
  @w String.duplicate("01", 32)

  setup do
    Den.Rooms.seed()
    key = String.duplicate("e1", 32)
    Den.Rooms.admit(key, DateTime.add(DateTime.utc_now(), 3600, :second) |> DateTime.truncate(:second))
    s = Phoenix.Token.sign(DenWeb.Endpoint, "den", %{key: key})
    on_exit(fn -> Application.delete_env(:den, :limits) end)
    %{s: s}
  end

  defp authed(s), do: build_conn() |> put_req_header("content-type", "application/octet-stream") |> put_req_header("authorization", "Bearer " <> s)

  defp up(conn, id, bytes, base, write \\ @w) do
    conn
    |> put_req_header("content-length", "#{byte_size(bytes)}")
    |> put_req_header("x-note-write", write)
    |> put_req_header("x-note-base", "#{base}")
    |> post("/notes/" <> id, bytes)
  end

  test "a page goes up and comes back, for admitted devices only", %{s: s} do
    anon = build_conn() |> put_req_header("content-type", "application/octet-stream")
    assert anon |> post("/notes/" <> @id, "x") |> json_response(401) == %{"error" => "enter the den first"}
    assert anon |> get("/notes/" <> @id) |> json_response(401) == %{"error" => "enter the den first"}
    assert up(authed(s), @id, "sealed", 0) |> json_response(200) == %{"version" => 1}
    got = authed(s) |> get("/notes/" <> @id)
    assert got.status == 200 and got.resp_body == "sealed"
    assert get_resp_header(got, "x-note-version") == ["1"]
    assert {:ok, _, 0} = DateTime.from_iso8601(hd(get_resp_header(got, "x-note-at")))
    got = authed(s) |> get("/notes/" <> @id <> "?v=1")
    assert got.resp_body == "sealed" and get_resp_header(got, "x-note-version") == ["1"]
    assert authed(s) |> get("/notes/" <> @other) |> json_response(404)
  end

  test "a stale base gets 409 with the den's version; another writer gets 403", %{s: s} do
    up(authed(s), @id, "a", 0)
    assert up(authed(s), @id, "b", 0) |> json_response(409) == %{"version" => 1}
    assert up(authed(s), @id, "b", 1, String.duplicate("02", 32)) |> json_response(403)
    assert up(authed(s), @id, "b", 1) |> json_response(200) == %{"version" => 2}
  end

  test "a body longer than content-length, or past note_max, is 413 and keeps nothing", %{s: s} do
    c = authed(s) |> put_req_header("x-note-write", @w) |> put_req_header("x-note-base", "0")
    assert c |> put_req_header("content-length", "3") |> post("/notes/" <> @id, "sealed") |> json_response(413)
    assert c |> post("/notes/" <> @id, "sealed") |> json_response(413), "no length sent first"
    Application.put_env(:den, :limits, %{note_max: 4})
    assert up(authed(s), @id, "12345", 0) |> json_response(413)
    assert Den.Notes.get(@id, :latest) == :error
  end

  test "quota: past note_writes a day is 429, and the item is unchanged", %{s: s} do
    Application.put_env(:den, :limits, %{note_writes: 1})
    assert up(authed(s), @id, "a", 0) |> json_response(200)
    assert up(authed(s), @id, "b", 1) |> json_response(429) == %{"error" => "this device has written enough to the notebook today"}
    assert {:ok, %{version: 1, bytes: "a"}} = Den.Notes.get(@id, :latest)
  end

  test "versions and latest", %{s: s} do
    up(authed(s), @id, "a", 0)
    up(authed(s), @id, "bb", 1)
    %{"versions" => vs} = authed(s) |> get("/notes/#{@id}/versions") |> json_response(200)
    assert Enum.map(vs, & &1["version"]) == [2, 1]
    assert Enum.map(vs, & &1["size"]) == [2, 1]
    assert %{"versions" => %{@id => 2} = m} = authed(s) |> put_req_header("content-type", "application/json") |> post("/notes/versions", Jason.encode!(%{ids: [@id, @other]})) |> json_response(200)
    refute Map.has_key?(m, @other)
  end

  test "delete with the write secret is 204, then 404", %{s: s} do
    up(authed(s), @id, "a", 0)
    json = authed(s) |> put_req_header("content-type", "application/json")
    assert json |> post("/notes/#{@id}/delete", Jason.encode!(%{write: String.duplicate("02", 32)})) |> json_response(403)
    assert json |> post("/notes/#{@id}/delete", Jason.encode!(%{write: @w})) |> response(204)
    assert authed(s) |> get("/notes/" <> @id) |> json_response(404)
  end

  test "delete with a version is 409 with the current one when the page changed since", %{s: s} do
    up(authed(s), @id, "a", 0)
    up(authed(s), @id, "b", 1)
    json = authed(s) |> put_req_header("content-type", "application/json")
    assert json |> post("/notes/#{@id}/delete", Jason.encode!(%{write: @w, version: 1})) |> json_response(409) == %{"version" => 2}
    assert authed(s) |> get("/notes/" <> @id) |> response(200) == "b"
    assert json |> post("/notes/#{@id}/delete", Jason.encode!(%{write: @w, version: "2"})) |> json_response(400)
    assert json |> post("/notes/#{@id}/delete", Jason.encode!(%{write: @w, version: 2})) |> response(204)
    assert authed(s) |> get("/notes/" <> @id) |> json_response(404)
  end

  test "ways tells the page note_max" do
    assert build_conn() |> get("/door/ways") |> json_response(200) |> Map.get("note_max") == 1_000_000
  end
end
