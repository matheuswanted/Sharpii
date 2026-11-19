using Dapper;
using System;
using System.Collections.Generic;
using System.Data;
using System.Data.Common;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text.Json;
using VendorSmart.Core.Common.Utils;

namespace GridSystems.Delorean.VendorBR.Data;

public class StoreProcedureMapping
{
    public Dictionary<string, List<string>> Mappings { get; private set; }
    public StoreProcedureMapping()
    {
        Mappings = JsonSerializer.Deserialize<Dictionary<string, List<string>>>(GetStoreProcedureMapping());
    }

    public string GetName(string tableName, string type, string query = null)
    {
        return StringUtils.JoinNonEmpty("_", tableName, type, query);
    }

    public static string GetStoreProcedureMapping()
    {
        var type = typeof(StoreProcedureMapping);
        using var stream = type.Assembly.GetManifestResourceStream($"{type.Assembly.GetName().Name}.Resources.StoreProcedureParameterMapping.json");
        using StreamReader sr = new(stream);

        return sr.ReadToEnd();
    }
}

internal class DapperLegacyAdapter(string entity, UnitOfWork unitOfWork, StoreProcedureMapping mapping) : IDataAdapter
{
    private readonly string _entity = entity;
    private readonly StoreProcedureMapping _mapping = mapping;
    private readonly UnitOfWork _unitOfWork = unitOfWork;

    private DynamicParameters BuildParameters(string procedure, object[] parameters)
    {
        if (parameters == null)
        {
            return null;
        }
        var dynamicParameters = new DynamicParameters();
        var mapping = _mapping.Mappings.GetValueOrDefault(procedure);

        for (var i = 0; i < mapping.Count; i++)
        {
            dynamicParameters.Add(mapping[i], parameters[i]);
        }

        return dynamicParameters;
    }

    private DynamicParameters BuildParameters<T>(string procedure, T data)
    {
        var dynamicParameters = new DynamicParameters();
        var mapping = _mapping.Mappings.GetValueOrDefault(procedure);

        var type = data.GetType();

        foreach (var parameter in mapping)
        {
            var property = type.GetProperty(parameter, BindingFlags.IgnoreCase | BindingFlags.Instance | BindingFlags.Public);
            if (property != null)
            {
                dynamicParameters.Add(parameter, property.GetValue(data));
            }
            else
            {
                var field = type.GetField(parameter, BindingFlags.IgnoreCase | BindingFlags.Instance | BindingFlags.Public);
                dynamicParameters.Add(parameter, field.GetValue(data));
            }
        }

        return dynamicParameters;
    }

    public async Task<DbTransaction> BeginTransactionAsync()
    {
        return await _unitOfWork.BeginTransactionAsync();
    }

    public async Task RollbackTransactionAsync(DbTransaction transaction)
    {
        await _unitOfWork.RollbackTransactionAsync();
    }

    public async Task CommitTransactionAsync(DbTransaction transaction)
    {
        await _unitOfWork.CommitTransactionAsync();
    }

    public Task<int> ExecuteAsync(DbTransaction transaction, string filterName, params object[] parameterValues)
    {
        return ExecuteOperationAsync<int>(parameterValues, "EX", transaction, filterName);
    }

    public Task<int> ExecuteAsync(string filterName, params object[] parameterValues)
    {
        return ExecuteOperationAsync<int>(parameterValues, "EX", null, filterName);
    }

    public Task<IList<T>> GetAllAsync<T>()
    {
        return QueryAsync<T>(null, "GA");
    }

    public Task<IList<T>> GetByAsync<T>(string filterName, params object[] parameterValues)
    {
        return QueryAsync<T>(parameterValues, "GB", filterName);
    }

    public Task<T> GetOneAsync<T>(int id)
    {
        return QuerySingleAsync<T>(new object[] { id }, "GO");
    }

    public Task<int> AddAsync<T>(T dto, DbTransaction transaction = null)
    {
        return ExecuteOperationAsync<T, int>(dto, "A", transaction);
    }

    public Task UpdateAsync<T>(T dto, DbTransaction transaction = null)
    {
        return ExecuteOperationAsync<T, int>(dto, "U", transaction); ;
    }

    public Task<int> UpdateByAsync(DbTransaction transaction, string filterName, params object[] parameterValues)
    {
        return ExecuteOperationAsync<int>(parameterValues, "UB", transaction, filterName);
    }

    public Task<int> UpdateByAsync(string filterName, params object[] parameterValues)
    {
        return ExecuteOperationAsync<int>(parameterValues, "UB", null, filterName);
    }

    public Task DeleteAsync(int id, DbTransaction transaction)
    {
        return ExecuteOperationAsync<int>(new object[] { id }, "D", transaction); ;
    }

    private async Task<TR> ExecuteOperationAsync<T, TR>(T dto, string operation, DbTransaction transaction = null, string filter = null)
    {
        var procedure = _mapping.GetName(_entity, operation, filter);
        var parameters = BuildParameters(procedure, dto);
        return await WrapInTransaction(transaction, async (conn, trx) => await conn.ExecuteScalarAsync<TR>(procedure, parameters, trx, null, CommandType.StoredProcedure));
    }

    private async Task<T> ExecuteOperationAsync<T>(object[] parameters, string operation, DbTransaction transaction = null, string filter = null)
    {
        var procedure = _mapping.GetName(_entity, operation, filter);
        var procedureParameters = BuildParameters(procedure, parameters);
        return await WrapInTransaction(transaction, async (conn, trx) => await conn.ExecuteScalarAsync<T>(procedure, procedureParameters, trx, null, CommandType.StoredProcedure));
    }

    private async Task<T> QuerySingleAsync<T>(object[] parameters, string operation, string filter = null)
    {
        var procedure = _mapping.GetName(_entity, operation, filter);
        var procedureParameters = BuildParameters(procedure, parameters);
        await using var conn = _unitOfWork.CreateConnection();
        return await conn.QuerySingleAsync<T>(procedure, procedureParameters, null, null, CommandType.StoredProcedure);
    }

    private async Task<IList<T>> QueryAsync<T>(object[] parameters, string operation, string filter = null)
    {
        var procedure = _mapping.GetName(_entity, operation, filter);
        var procedureParameters = BuildParameters(procedure, parameters);
        await using var conn = _unitOfWork.CreateConnection();
        return (await conn.QueryAsync<T>(procedure, procedureParameters, null, null, CommandType.StoredProcedure)).ToList();
    }

    private async Task<T> WrapInTransaction<T>(DbTransaction transaction, Func<DbConnection, DbTransaction, Task<T>> foo)
    {
        var conn = transaction?.Connection ?? _unitOfWork.CreateConnection();
        try
        {
            return await foo(conn, transaction);
        }
        finally
        {
            if (transaction is null)
            {
                await conn.DisposeAsync();
            }
        }
    }
}
