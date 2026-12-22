// Runs requests through Microsoft's ADOMD.NET client and prints typed results as JSON, for
// tests/live.rs to compare with the driver's. It reads its input, token included, from stdin.

using System.Data;
using System.Globalization;
using System.Text;
using System.Text.Json;
using Microsoft.AnalysisServices.AdomdClient;

Console.InputEncoding = Console.OutputEncoding = new UTF8Encoding(false);
var input = JsonSerializer.Deserialize<Input>(Console.In.ReadToEnd(), JsonSerializerOptions.Web)!;
using var connection = new AdomdConnection(input.Connection);
if (input.Token is { } token)
{
    connection.AccessToken = new Microsoft.AnalysisServices.AccessToken(token, DateTimeOffset.UtcNow.AddMinutes(30));
}
connection.Open();
Console.Write(JsonSerializer.Serialize(input.Requests.Select(Run).ToList(), JsonSerializerOptions.Web));

Output Run(Request request)
{
    var rowsets = new List<Rowset>();
    try
    {
        if (request.Discover is { } name)
        {
            var table = connection.GetSchemaDataSet(name, new AdomdRestrictionCollection()).Tables[0];
            rowsets.Add(new(
                table.Columns.Cast<DataColumn>().Select(c => c.ColumnName).ToList(),
                table.Rows.Cast<DataRow>().Select(r => r.ItemArray.Select(Cell).ToList()).ToList()));
        }
        else
        {
            using var command = new AdomdCommand(request.Query, connection);
            using var reader = command.ExecuteReader();
            do
            {
                var rowset = new Rowset(
                    Enumerable.Range(0, reader.FieldCount).Select(reader.GetName).ToList(), []);
                while (reader.Read())
                {
                    rowset.Rows.Add(Enumerable.Range(0, reader.FieldCount)
                        .Select(i => Cell(reader.GetValue(i))).ToList());
                }
                rowsets.Add(rowset);
            } while (reader.NextResult());
        }
        return new(rowsets, null);
    }
    catch (AdomdErrorResponseException e)
    {
        var error = e.Errors[0];
        return new(rowsets, new((uint)error.ErrorCode, error.Message));
    }
}

// A type letter, a colon and an exact text form. Null is a blank.
static string? Cell(object? value) => value switch
{
    null or DBNull => null,
    string s => "s:" + s,
    bool b => b ? "b:true" : "b:false",
    double d => "r:" + BitConverter.DoubleToUInt64Bits(d),
    float f => "f:" + BitConverter.SingleToUInt32Bits(f),
    decimal m => "m:" + m.ToString(CultureInfo.InvariantCulture),
    DateTime t => "t:" + t.Ticks,
    Guid g => "s:" + g.ToString("D"),
    byte[] b => "x:" + Convert.ToBase64String(b),
    sbyte or byte or short or ushort or int or uint or long or ulong =>
        "i:" + Convert.ToString(value, CultureInfo.InvariantCulture),
    _ => "?:" + value.GetType().FullName,
};

record Input(string Connection, string? Token, List<Request> Requests);
record Request(string? Query, string? Discover);
record Rowset(List<string> Columns, List<List<string?>> Rows);
record Failure(uint Code, string Text);
record Output(List<Rowset> Rowsets, Failure? Error);
