defmodule Den.Repo.Migrations.DenNotes do
  use Ecto.Migration

  # The notebook store (Den.Notes): sealed items under a random id, each with
  # the SHA-256 of its write secret and its kept versions. The den sees ids,
  # sizes, version numbers and times, never the text.
  def change do
    create table(:notes, primary_key: false) do
      add :id, :string, primary_key: true
      add :version, :integer, null: false
      add :write_hash, :string, null: false
      add :updated_at, :utc_datetime, null: false
    end

    create table(:note_versions, primary_key: false) do
      add :id, :string, primary_key: true
      add :version, :integer, primary_key: true
      add :bytes, :binary, null: false
      add :size, :integer, null: false
      add :made_at, :utc_datetime, null: false
    end

    create index(:note_versions, [:id])
  end
end
