defmodule DenWeb.NoteController do
  @moduledoc """
  The notebook's sealed pages in and out, for admitted devices only. The bytes
  are ciphertext; the den sees ids, sizes, version numbers and times.
  """
  use DenWeb, :controller

  defp device(conn), do: DenWeb.Session.device(conn)

  defp denied(conn), do: conn |> put_status(401) |> json(%{error: "enter the den first"})

  # A page is refused by its declared size before a byte is read, and its
  # bytes counted against the day's allowance up front.
  def write(conn, %{"id" => id}) do
    with {:ok, key} <- device(conn),
         {:ok, size} <- declared(conn),
         {:ok, base} <- base(conn),
         write when is_binary(write) <- List.first(get_req_header(conn, "x-note-write")) || {:error, :forbidden},
         true <- Den.Limits.disk_ok?() || {:error, :disk},
         :ok <- Den.Rooms.quota(key, "note_write", Den.Limits.get(:note_writes)),
         :ok <- Den.Rooms.quota(key, "note_bytes", Den.Limits.get(:note_bytes), size),
         {:ok, bytes, conn} <- body(conn, size),
         {:ok, v} <- Den.Notes.put(id, write, base, bytes) do
      json(conn, %{version: v})
    else
      :error -> denied(conn)
      {:error, :conflict, v} -> conn |> put_status(409) |> json(%{version: v})
      {:error, :forbidden} -> conn |> put_status(403) |> json(%{error: "that page belongs to another writer"})
      {:error, :size} -> conn |> put_status(413) |> json(%{error: "a page is at most #{Den.Limits.get(:note_max)} bytes here, and its length is sent first"})
      {:error, :quota} -> conn |> put_status(429) |> json(%{error: "this device has written enough to the notebook today"})
      {:error, :disk} -> conn |> put_status(507) |> json(%{error: "the den is full for now; try again later"})
      {:error, :full} -> conn |> put_status(507) |> json(%{error: "the den is full for now; try again later"})
      _ -> conn |> put_status(400) |> json(%{error: "could not read the page"})
    end
  end

  defp declared(conn) do
    with [v] <- get_req_header(conn, "content-length"),
         {n, ""} when n > 0 <- Integer.parse(v),
         true <- n <= Den.Limits.get(:note_max) do
      {:ok, n}
    else
      _ -> {:error, :size}
    end
  end

  defp base(conn) do
    with [v] <- get_req_header(conn, "x-note-base"),
         {n, ""} when n >= 0 <- Integer.parse(v) do
      {:ok, n}
    else
      _ -> {:error, :bad}
    end
  end

  # At most `size` bytes (itself at most note_max) are held; more or fewer than declared is refused.
  defp body(conn, size), do: read(conn, [], 0, size)

  defp read(conn, acc, n, size) do
    case Plug.Conn.read_body(conn, length: size + 1, read_length: 1_000_000) do
      {status, chunk, conn} when status in [:ok, :more] ->
        n = n + byte_size(chunk)

        cond do
          n > size -> {:error, :size}
          status == :more -> read(conn, [acc, chunk], n, size)
          n == size -> {:ok, IO.iodata_to_binary([acc, chunk]), conn}
          true -> {:error, :size}
        end

      other ->
        other
    end
  end

  def show(conn, %{"id" => id} = params) do
    case device(conn) do
      {:ok, _} ->
        with {:ok, v} <- wanted(params),
             {:ok, %{version: version, bytes: bytes, at: at}} <- Den.Notes.get(id, v) do
          conn
          |> put_resp_content_type("application/octet-stream")
          |> put_resp_header("x-note-version", Integer.to_string(version))
          |> put_resp_header("x-note-at", DateTime.to_iso8601(at))
          |> put_resp_header("cache-control", "no-store")
          |> send_resp(200, bytes)
        else
          _ -> conn |> put_status(404) |> json(%{error: "no such page"})
        end

      :error ->
        denied(conn)
    end
  end

  defp wanted(%{"v" => v}) do
    case Integer.parse(v) do
      {n, ""} when n > 0 -> {:ok, n}
      _ -> :error
    end
  end

  defp wanted(_), do: {:ok, :latest}

  def versions(conn, %{"id" => id}) do
    case device(conn) do
      {:ok, _} ->
        list = Den.Notes.versions(id) |> Enum.map(&%{version: &1.version, size: &1.size, at: DateTime.to_iso8601(&1.at)})
        json(conn, %{versions: list})

      :error ->
        denied(conn)
    end
  end

  def latest(conn, params) do
    with {:ok, _} <- device(conn),
         ids when is_list(ids) and length(ids) <= 500 <- params["ids"],
         true <- Enum.all?(ids, &is_binary/1) do
      json(conn, %{versions: Den.Notes.latest(ids)})
    else
      :error -> denied(conn)
      _ -> conn |> put_status(400) |> json(%{error: "send up to 500 ids"})
    end
  end

  # "version" (optional): delete only while the page is at that version;
  # otherwise 409 with the one it is at.
  def delete(conn, %{"id" => id} = params) do
    with {:ok, _} <- device(conn),
         {:ok, version} <- delete_version(params["version"]),
         :ok <- Den.Notes.delete(id, params["write"], version) do
      send_resp(conn, 204, "")
    else
      :error -> denied(conn)
      {:error, :conflict, v} -> conn |> put_status(409) |> json(%{version: v})
      {:error, :version} -> conn |> put_status(400) |> json(%{error: "version is a whole number"})
      _ -> conn |> put_status(403) |> json(%{error: "that page belongs to another writer"})
    end
  end

  defp delete_version(nil), do: {:ok, nil}
  defp delete_version(v) when is_integer(v) and v >= 0, do: {:ok, v}
  defp delete_version(_), do: {:error, :version}
end
